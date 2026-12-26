// Package bloodgres manages embedded `bloodgres serve` PostgreSQL-compatible database
// processes from Go 1.22+ with zero third-party module dependencies.
//
// Exposed connection strings work directly with pgx/v5, pgxpool, database/sql, GORM,
// sqlc, Gin, Echo, and Fiber, and the package includes a lightweight pure-stdlib
// PostgreSQL v3.0 TCP client for smoke tests and schema bootstrapping.
package bloodgres

import (
	"bufio"
	"bytes"
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"net"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"
)

const (
	defaultStartupTimeout = 15 * time.Second
	shutdownGracePeriod   = 5 * time.Second
	maxLogBytes           = 16 * 1024
	protocolVersion30     = 196608
	sslRequestCode        = 80877103
	cancelRequestCode     = 80877102
	maxFrameBytes         = 256 * 1024 * 1024
)

// Options configures a Bloodgres server started via Start.
type Options struct {
	// DataDir enables durable storage (`bloodgres serve --dir <DataDir>`).
	// When empty, Bloodgres runs purely in memory (`--memory`).
	DataDir string

	// Database is the primary database name pre-created on startup (defaults to "postgres").
	Database string

	// Databases lists additional databases to pre-create (`--db <name>`).
	Databases []string

	// BinaryPath overrides automatic lookup of the `bloodgres` CLI binary.
	// When empty, BLOODGRES_BIN, PATH, and local build outputs are checked.
	BinaryPath string

	// StartupTimeout caps how long Start waits for `--ready-file` (defaults to 15s).
	StartupTimeout time.Duration
}

// Server represents a running `bloodgres serve` subprocess.
type Server struct {
	cmd         *exec.Cmd
	doneCh      chan error
	closeOnce   sync.Once
	closeErr    error
	host        string
	port        int
	username    string
	password    string
	database    string
	tcpURL      string
	udsURL      string
	databaseURL string
	socketDir   string
}

// Start launches `bloodgres serve --ready-file`, waits until it is accepting PostgreSQL
// connections, deletes the temporary ready-file immediately, and returns the Server handle.
//
// Cancelling ctx aborts startup; once Start returns, call Server.Close to stop the process.
func Start(ctx context.Context, opts Options) (*Server, error) {
	if ctx == nil {
		ctx = context.Background()
	}

	binPath, err := resolveBinary(opts.BinaryPath)
	if err != nil {
		return nil, err
	}

	dbs, err := collectDatabases(opts.Database, opts.Databases)
	if err != nil {
		return nil, err
	}

	timeout := opts.StartupTimeout
	if timeout <= 0 {
		timeout = defaultStartupTimeout
	}

	readyDir, err := os.MkdirTemp("", "bloodgres-go-*")
	if err != nil {
		return nil, fmt.Errorf("bloodgres: create temp dir: %w", err)
	}
	defer os.RemoveAll(readyDir)
	if runtime.GOOS != "windows" {
		_ = os.Chmod(readyDir, 0o700)
	}
	readyFile := filepath.Join(readyDir, "ready.env")

	args := []string{"serve"}
	if opts.DataDir != "" {
		absDir, absErr := filepath.Abs(opts.DataDir)
		if absErr != nil {
			return nil, fmt.Errorf("bloodgres: resolve data dir: %w", absErr)
		}
		args = append(args, "--dir", absDir)
	} else {
		args = append(args, "--memory")
	}
	for _, db := range dbs {
		args = append(args, "--db", db)
	}
	args = append(args, "--ready-file", readyFile)

	cmd := exec.Command(binPath, args...)
	logs := newLimitedBuffer(maxLogBytes)
	cmd.Stdout = logs
	cmd.Stderr = logs

	if err := cmd.Start(); err != nil {
		return nil, fmt.Errorf("bloodgres: start %q: %w", binPath, err)
	}

	doneCh := make(chan error, 1)
	go func() {
		doneCh <- cmd.Wait()
		close(doneCh)
	}()

	ready, err := waitForReadyFile(ctx, readyFile, timeout, doneCh, logs)
	if err != nil {
		_ = killAndWait(cmd, doneCh)
		return nil, err
	}

	tcpRaw := ready["TCP_URL"]
	if tcpRaw == "" {
		_ = killAndWait(cmd, doneCh)
		return nil, errors.New("bloodgres: ready-file missing TCP_URL")
	}
	udsRaw := ready["UDS_URL"]
	if udsRaw == "" {
		udsRaw = tcpRaw
	}
	dbURL := ready["DATABASE_URL"]
	if dbURL == "" {
		dbURL = udsRaw
	}

	fallbackPort, err := strconv.Atoi(ready["PORT"])
	if err != nil || fallbackPort <= 0 {
		_ = killAndWait(cmd, doneCh)
		return nil, fmt.Errorf("bloodgres: invalid PORT %q in ready-file", ready["PORT"])
	}

	primaryDB := "postgres"
	if len(dbs) > 0 {
		primaryDB = dbs[0]
	}
	parsed, err := parseTCPURL(tcpRaw, fallbackPort, primaryDB)
	if err != nil {
		_ = killAndWait(cmd, doneCh)
		return nil, err
	}

	socketDir := ""
	if parsedUDS, parseErr := url.Parse(udsRaw); parseErr == nil {
		socketDir = parsedUDS.Query().Get("host")
	}

	return &Server{
		cmd:         cmd,
		doneCh:      doneCh,
		host:        parsed.host,
		port:        parsed.port,
		username:    parsed.username,
		password:    parsed.password,
		database:    parsed.database,
		tcpURL:      tcpRaw,
		udsURL:      udsRaw,
		databaseURL: dbURL,
		socketDir:   socketDir,
	}, nil
}

// NewTestServer starts an ephemeral Bloodgres server tied to t's lifecycle via t.Cleanup.
// Pass an optional Options value to customize Database, DataDir, or BinaryPath.
func NewTestServer(t testing.TB, opts ...Options) *Server {
	t.Helper()
	var cfg Options
	if len(opts) > 0 {
		cfg = opts[0]
	}
	srv, err := Start(context.Background(), cfg)
	if err != nil {
		t.Fatalf("bloodgres: failed to start test server: %v", err)
	}
	t.Cleanup(func() {
		if err := srv.Close(); err != nil {
			t.Errorf("bloodgres: failed to stop test server: %v", err)
		}
	})
	return srv
}

// TCPURL returns the authenticated loopback TCP PostgreSQL connection URL.
// Treat this string as a secret.
func (s *Server) TCPURL() string { return s.tcpURL }

// UDSURL returns the preferred Unix domain socket PostgreSQL URL (equal to TCPURL on Windows).
func (s *Server) UDSURL() string { return s.udsURL }

// DatabaseURL returns the default DATABASE_URL emitted by `bloodgres serve`.
func (s *Server) DatabaseURL() string { return s.databaseURL }

// PgxDSN returns a connection string compatible with pgx/v5, pgxpool, pgx/v5/stdlib,
// database/sql, and GORM across Linux, macOS, and Windows.
func (s *Server) PgxDSN() string { return s.tcpURL }

// UDSDSN returns a libpq/pgx keyword-value DSN targeting the local 0700 Unix domain socket
// when available, falling back to TCPURL on platforms without UDS.
func (s *Server) UDSDSN() string {
	if s.socketDir == "" || runtime.GOOS == "windows" {
		return s.tcpURL
	}
	return fmt.Sprintf(
		"host=%s port=%d user=%s dbname=%s sslmode=disable",
		s.socketDir, s.port, s.username, s.database,
	)
}

// Port returns the ephemeral loopback TCP port bound by Bloodgres.
func (s *Server) Port() int { return s.port }

// Host returns the bound loopback host ("127.0.0.1").
func (s *Server) Host() string { return s.host }

// Username returns the PostgreSQL username ("postgres").
func (s *Server) Username() string { return s.username }

// Password returns the per-instance loopback TCP authentication token.
func (s *Server) Password() string { return s.password }

// Database returns the primary database name.
func (s *Server) Database() string { return s.database }

// SocketDir returns the 0700 directory containing `.s.PGSQL.<port>` on Unix, or "".
func (s *Server) SocketDir() string { return s.socketDir }

// String returns a safe summary with credentials redacted.
func (s *Server) String() string {
	return fmt.Sprintf(
		"BloodgresServer{host:%q, port:%d, database:%q}",
		s.host, s.port, s.database,
	)
}

// Close sends SIGTERM so durable `--dir` servers flush a clean checkpoint, waits up to 5s,
// and falls back to SIGKILL if needed. Close is safe to call multiple times.
func (s *Server) Close() error {
	s.closeOnce.Do(func() {
		if s.cmd == nil || s.cmd.Process == nil {
			return
		}

		// Already exited?
		select {
		case err := <-s.doneCh:
			s.closeErr = normalizeExitError(err)
			return
		default:
		}

		forcedWindowsKill := false
		if err := s.cmd.Process.Signal(syscall.SIGTERM); err != nil {
			// Windows does not support SIGTERM; fall back to Kill.
			forcedWindowsKill = runtime.GOOS == "windows"
			_ = s.cmd.Process.Kill()
		}

		timer := time.NewTimer(shutdownGracePeriod)
		defer timer.Stop()

		select {
		case err := <-s.doneCh:
			if forcedWindowsKill {
				s.closeErr = nil
			} else {
				s.closeErr = normalizeExitError(err)
			}
		case <-timer.C:
			_ = s.cmd.Process.Kill()
			s.closeErr = normalizeExitError(<-s.doneCh)
		}
	})
	return s.closeErr
}

// --- Pure-stdlib PostgreSQL v3.0 Wire Client ---

// PGError represents a PostgreSQL ErrorResponse returned by Bloodgres.
type PGError struct {
	Code     string
	Message  string
	Detail   string
	Hint     string
	Severity string
}

func (e *PGError) Error() string {
	var b strings.Builder
	fmt.Fprintf(&b, "[%s] %s", e.Code, e.Message)
	if e.Detail != "" {
		fmt.Fprintf(&b, " (detail: %s)", e.Detail)
	}
	if e.Hint != "" {
		fmt.Fprintf(&b, " (hint: %s)", e.Hint)
	}
	return b.String()
}

// QueryResult holds text-formatted rows returned by Conn.Query.
// A nil *string element represents SQL NULL.
type QueryResult struct {
	Columns    []string
	TypeOIDs   []uint32
	Rows       [][]*string
	CommandTag string
}

// Scalar returns the first column of the first row.
func (r *QueryResult) Scalar() (string, error) {
	if len(r.Rows) == 0 || len(r.Rows[0]) == 0 {
		return "", fmt.Errorf("bloodgres: query returned no scalar value (tag=%q)", r.CommandTag)
	}
	if r.Rows[0][0] == nil {
		return "", nil
	}
	return *r.Rows[0][0], nil
}

// Conn is a lightweight pure-stdlib PostgreSQL v3.0 TCP connection.
type Conn struct {
	mu               sync.Mutex
	conn             net.Conn
	r                *bufio.Reader
	host             string
	port             int
	backendPID       int32
	backendSecretKey int32
	txStatus         byte
	serverParams     map[string]string
	closed           bool
}

// Connect opens a pure-stdlib authenticated PostgreSQL v3.0 TCP connection to the server's
// primary database.
func (s *Server) Connect(ctx context.Context) (*Conn, error) {
	return DialPG(ctx, s.host, s.port, s.username, s.password, s.database)
}

// DialPG opens and authenticates a PostgreSQL v3.0 TCP connection directly.
func DialPG(ctx context.Context, host string, port int, username, password, database string) (*Conn, error) {
	if ctx == nil {
		ctx = context.Background()
	}
	dialer := net.Dialer{Timeout: 10 * time.Second}
	rawConn, err := dialer.DialContext(ctx, "tcp", net.JoinHostPort(host, strconv.Itoa(port)))
	if err != nil {
		return nil, fmt.Errorf("bloodgres: dial %s:%d: %w", host, port, err)
	}
	if tcp, ok := rawConn.(*net.TCPConn); ok {
		_ = tcp.SetNoDelay(true)
	}

	c := &Conn{
		conn:         rawConn,
		r:            bufio.NewReaderSize(rawConn, 8192),
		host:         host,
		port:         port,
		txStatus:     'I',
		serverParams: make(map[string]string),
	}
	if err := c.handshake(username, password, database); err != nil {
		_ = rawConn.Close()
		return nil, err
	}
	return c, nil
}

func (c *Conn) handshake(username, password, database string) error {
	// 1. SSLRequest -> expect single-byte 'N'.
	var sslReq [8]byte
	binary.BigEndian.PutUint32(sslReq[0:4], 8)
	binary.BigEndian.PutUint32(sslReq[4:8], sslRequestCode)
	if _, err := c.conn.Write(sslReq[:]); err != nil {
		return fmt.Errorf("bloodgres: write SSLRequest: %w", err)
	}
	reply, err := c.r.ReadByte()
	if err != nil {
		return fmt.Errorf("bloodgres: read SSLRequest reply: %w", err)
	}
	if reply != 'N' {
		return &PGError{
			Code:    "0A000",
			Message: fmt.Sprintf("unexpected SSLRequest response byte: %q (%d)", reply, reply),
		}
	}

	// 2. StartupMessage (protocol 3.0).
	startup := encodeStartupMessage(username, database)
	if _, err := c.conn.Write(startup); err != nil {
		return fmt.Errorf("bloodgres: write StartupMessage: %w", err)
	}

	// 3. Authentication & startup messages through ReadyForQuery ('Z').
	passwordSent := false
	for {
		tag, payload, err := c.readFrame()
		if err != nil {
			return err
		}
		switch tag {
		case 'R':
			if len(payload) < 4 {
				return &PGError{Code: "08P01", Message: "truncated Authentication frame"}
			}
			authType := binary.BigEndian.Uint32(payload[0:4])
			switch authType {
			case 0:
				// AuthenticationOk
			case 3:
				// AuthenticationCleartextPassword
				if passwordSent {
					return &PGError{Code: "28P01", Message: "server requested password twice"}
				}
				if _, err := c.conn.Write(encodePasswordMessage(password)); err != nil {
					return fmt.Errorf("bloodgres: write PasswordMessage: %w", err)
				}
				passwordSent = true
			default:
				return &PGError{
					Code:    "0A000",
					Message: fmt.Sprintf("unsupported PostgreSQL auth method: %d", authType),
				}
			}
		case 'S':
			c.recordParam(payload)
		case 'K':
			if len(payload) >= 8 {
				c.backendPID = int32(binary.BigEndian.Uint32(payload[0:4]))
				c.backendSecretKey = int32(binary.BigEndian.Uint32(payload[4:8]))
			}
		case 'N':
			// NoticeResponse
		case 'E':
			return parseErrorResponse(payload)
		case 'Z':
			if len(payload) > 0 {
				c.txStatus = payload[0]
			}
			return nil
		}
	}
}

// Query executes a SQL statement via the PostgreSQL Simple Query protocol.
func (c *Conn) Query(sql string) (*QueryResult, error) {
	c.mu.Lock()
	defer c.mu.Unlock()

	if c.closed {
		return nil, errors.New("bloodgres: connection is closed")
	}
	if _, err := c.conn.Write(encodeSimpleQuery(sql)); err != nil {
		return nil, fmt.Errorf("bloodgres: write Query: %w", err)
	}

	res := &QueryResult{}
	var pendingErr *PGError

	for {
		tag, payload, err := c.readFrame()
		if err != nil {
			if pendingErr != nil {
				return nil, pendingErr
			}
			return nil, err
		}
		switch tag {
		case 'T':
			res.Columns, res.TypeOIDs = parseRowDescription(payload)
			res.Rows = nil
		case 'D':
			res.Rows = append(res.Rows, parseDataRow(payload))
		case 'C':
			res.CommandTag = readCString(payload, 0)
		case 'I':
			res.CommandTag = ""
		case 'S':
			c.recordParam(payload)
		case 'N':
			// NoticeResponse
		case 'E':
			if pendingErr == nil {
				pendingErr = parseErrorResponse(payload)
			}
		case 'Z':
			if len(payload) > 0 {
				c.txStatus = payload[0]
			}
			if pendingErr != nil {
				return nil, pendingErr
			}
			return res, nil
		}
	}
}

// Exec executes a SQL statement and returns its PostgreSQL CommandComplete tag.
func (c *Conn) Exec(sql string) (string, error) {
	res, err := c.Query(sql)
	if err != nil {
		return "", err
	}
	return res.CommandTag, nil
}

// CancelQuery sends an out-of-band PostgreSQL CancelRequest on a fresh TCP socket.
func (c *Conn) CancelQuery(ctx context.Context) error {
	if c.backendPID == 0 && c.backendSecretKey == 0 {
		return errors.New("bloodgres: BackendKeyData not received")
	}
	if ctx == nil {
		ctx = context.Background()
	}
	dialer := net.Dialer{Timeout: 5 * time.Second}
	raw, err := dialer.DialContext(ctx, "tcp", net.JoinHostPort(c.host, strconv.Itoa(c.port)))
	if err != nil {
		return err
	}
	defer raw.Close()

	var frame [16]byte
	binary.BigEndian.PutUint32(frame[0:4], 16)
	binary.BigEndian.PutUint32(frame[4:8], cancelRequestCode)
	binary.BigEndian.PutUint32(frame[8:12], uint32(c.backendPID))
	binary.BigEndian.PutUint32(frame[12:16], uint32(c.backendSecretKey))
	_, err = raw.Write(frame[:])
	return err
}

// BackendPID returns the backend process/session ID from BackendKeyData.
func (c *Conn) BackendPID() int32 { return c.backendPID }

// TxStatus returns the latest ReadyForQuery transaction status ('I', 'T', or 'E').
func (c *Conn) TxStatus() byte { return c.txStatus }

// Close sends PostgreSQL Terminate ('X') and closes the underlying TCP connection.
func (c *Conn) Close() error {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.closed {
		return nil
	}
	c.closed = true
	_, _ = c.conn.Write([]byte{'X', 0, 0, 0, 4})
	return c.conn.Close()
}

func (c *Conn) readFrame() (byte, []byte, error) {
	var header [5]byte
	if _, err := io.ReadFull(c.r, header[:]); err != nil {
		return 0, nil, err
	}
	length := int(binary.BigEndian.Uint32(header[1:5]))
	if length < 4 || length > maxFrameBytes {
		return 0, nil, &PGError{
			Code:    "08P01",
			Message: fmt.Sprintf("invalid PostgreSQL frame length: %d", length),
		}
	}
	payload := make([]byte, length-4)
	if _, err := io.ReadFull(c.r, payload); err != nil {
		return 0, nil, err
	}
	return header[0], payload, nil
}

func (c *Conn) recordParam(payload []byte) {
	nul := bytes.IndexByte(payload, 0)
	if nul < 0 {
		return
	}
	k := string(payload[:nul])
	v := readCString(payload, nul+1)
	c.serverParams[k] = v
}

// --- Internal Helpers ---

func collectDatabases(primary string, extra []string) ([]string, error) {
	var out []string
	seen := make(map[string]struct{})
	add := func(name string) error {
		if name == "" || strings.ContainsRune(name, '\x00') {
			return errors.New("bloodgres: database name must be non-empty and must not contain NUL")
		}
		if _, dup := seen[name]; !dup {
			seen[name] = struct{}{}
			out = append(out, name)
		}
		return nil
	}
	if primary != "" {
		if err := add(primary); err != nil {
			return nil, err
		}
	}
	for _, db := range extra {
		if err := add(db); err != nil {
			return nil, err
		}
	}
	return out, nil
}

func resolveBinary(explicit string) (string, error) {
	if explicit != "" {
		if isExecutableFile(explicit) {
			return explicit, nil
		}
		return "", fmt.Errorf("bloodgres: configured BinaryPath is not executable: %s", explicit)
	}
	if envBin := strings.TrimSpace(os.Getenv("BLOODGRES_BIN")); envBin != "" {
		if isExecutableFile(envBin) {
			return envBin, nil
		}
		return "", fmt.Errorf("bloodgres: BLOODGRES_BIN is not executable: %s", envBin)
	}
	exe := "bloodgres"
	if runtime.GOOS == "windows" {
		exe = "bloodgres.exe"
	}
	if found, err := exec.LookPath(exe); err == nil {
		return found, nil
	}
	fallbacks := []string{
		filepath.Join("target", "release", exe),
		filepath.Join("target", "debug", exe),
		filepath.Join("..", "..", "target", "release", exe),
		filepath.Join("..", "..", "target", "debug", exe),
	}
	for _, candidate := range fallbacks {
		if isExecutableFile(candidate) {
			if abs, err := filepath.Abs(candidate); err == nil {
				return abs, nil
			}
			return candidate, nil
		}
	}
	return "", errors.New("bloodgres: binary not found (set BLOODGRES_BIN, Options.BinaryPath, or PATH)")
}

func isExecutableFile(path string) bool {
	info, err := os.Stat(path)
	if err != nil || info.IsDir() {
		return false
	}
	if runtime.GOOS == "windows" {
		return true
	}
	return info.Mode()&0o111 != 0
}

func waitForReadyFile(
	ctx context.Context,
	readyFile string,
	timeout time.Duration,
	doneCh <-chan error,
	logs *limitedBuffer,
) (map[string]string, error) {
	deadline := time.NewTimer(timeout)
	defer deadline.Stop()
	ticker := time.NewTicker(10 * time.Millisecond)
	defer ticker.Stop()

	for {
		if data, err := os.ReadFile(readyFile); err == nil {
			kv := parseKeyValues(string(data))
			if kv["TCP_URL"] != "" && kv["PORT"] != "" {
				return kv, nil
			}
		}

		select {
		case <-ctx.Done():
			return nil, fmt.Errorf("bloodgres: startup cancelled: %w", ctx.Err())
		case exitErr := <-doneCh:
			return nil, fmt.Errorf("bloodgres: server exited prematurely (%v)%s", exitErr, formatLogs(logs))
		case <-deadline.C:
			return nil, fmt.Errorf("bloodgres: timed out after %s waiting for ready-file%s", timeout, formatLogs(logs))
		case <-ticker.C:
		}
	}
}

func killAndWait(cmd *exec.Cmd, doneCh <-chan error) error {
	if cmd != nil && cmd.Process != nil {
		_ = cmd.Process.Kill()
	}
	select {
	case err := <-doneCh:
		return err
	case <-time.After(2 * time.Second):
		return errors.New("bloodgres: timed out waiting for killed child")
	}
}

func normalizeExitError(err error) error {
	if err == nil {
		return nil
	}
	var exitErr *exec.ExitError
	if errors.As(err, &exitErr) && exitErr.ExitCode() == 0 {
		return nil
	}
	return err
}

func parseKeyValues(content string) map[string]string {
	m := make(map[string]string)
	for _, line := range strings.Split(content, "\n") {
		line = strings.TrimRight(line, "\r")
		if eq := strings.IndexByte(line, '='); eq > 0 {
			m[strings.TrimSpace(line[:eq])] = strings.TrimSpace(line[eq+1:])
		}
	}
	return m
}

type parsedTCPURL struct {
	host     string
	port     int
	username string
	password string
	database string
}

func parseTCPURL(raw string, fallbackPort int, fallbackDB string) (parsedTCPURL, error) {
	u, err := url.Parse(raw)
	if err != nil {
		return parsedTCPURL{}, fmt.Errorf("bloodgres: invalid TCP_URL: %w", err)
	}
	host := u.Hostname()
	if host == "" {
		host = "127.0.0.1"
	}
	port := fallbackPort
	if pStr := u.Port(); pStr != "" {
		if p, convErr := strconv.Atoi(pStr); convErr == nil && p > 0 {
			port = p
		}
	}
	username := "postgres"
	password := ""
	if u.User != nil {
		if name := u.User.Username(); name != "" {
			username = name
		}
		password, _ = u.User.Password()
	}
	db := fallbackDB
	if trimmed := strings.TrimPrefix(u.Path, "/"); trimmed != "" {
		db = trimmed
	}
	return parsedTCPURL{
		host:     host,
		port:     port,
		username: username,
		password: password,
		database: db,
	}, nil
}

func formatLogs(logs *limitedBuffer) string {
	text := strings.TrimSpace(logs.String())
	if text == "" {
		return ""
	}
	return "\n--- bloodgres output ---\n" + redactURLs(text)
}

func redactURLs(text string) string {
	lines := strings.Split(text, "\n")
	for i, line := range lines {
		idx := strings.Index(line, "postgres://")
		if idx < 0 {
			continue
		}
		rest := line[idx+len("postgres://"):]
		at := strings.IndexByte(rest, '@')
		colon := strings.IndexByte(rest, ':')
		if colon >= 0 && at > colon {
			lines[i] = line[:idx+len("postgres://")+colon+1] + "***" + rest[at:]
		}
	}
	return strings.Join(lines, "\n")
}

type limitedBuffer struct {
	mu  sync.Mutex
	max int
	buf bytes.Buffer
}

func newLimitedBuffer(max int) *limitedBuffer {
	return &limitedBuffer{max: max}
}

func (b *limitedBuffer) Write(p []byte) (int, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	rem := b.max - b.buf.Len()
	if rem > 0 {
		if len(p) > rem {
			b.buf.Write(p[:rem])
		} else {
			b.buf.Write(p)
		}
	}
	return len(p), nil
}

func (b *limitedBuffer) String() string {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.String()
}

func encodeStartupMessage(user, database string) []byte {
	var body bytes.Buffer
	var ver [4]byte
	binary.BigEndian.PutUint32(ver[:], protocolVersion30)
	body.Write(ver[:])
	writeCString(&body, "user")
	writeCString(&body, user)
	writeCString(&body, "database")
	writeCString(&body, database)
	writeCString(&body, "client_encoding")
	writeCString(&body, "UTF8")
	body.WriteByte(0)

	frame := make([]byte, 4+body.Len())
	binary.BigEndian.PutUint32(frame[0:4], uint32(len(frame)))
	copy(frame[4:], body.Bytes())
	return frame
}

func encodePasswordMessage(password string) []byte {
	frame := make([]byte, 1+4+len(password)+1)
	frame[0] = 'p'
	binary.BigEndian.PutUint32(frame[1:5], uint32(4+len(password)+1))
	copy(frame[5:], password)
	frame[len(frame)-1] = 0
	return frame
}

func encodeSimpleQuery(sql string) []byte {
	frame := make([]byte, 1+4+len(sql)+1)
	frame[0] = 'Q'
	binary.BigEndian.PutUint32(frame[1:5], uint32(4+len(sql)+1))
	copy(frame[5:], sql)
	frame[len(frame)-1] = 0
	return frame
}

func writeCString(buf *bytes.Buffer, s string) {
	buf.WriteString(s)
	buf.WriteByte(0)
}

func readCString(payload []byte, offset int) string {
	if offset >= len(payload) {
		return ""
	}
	if nul := bytes.IndexByte(payload[offset:], 0); nul >= 0 {
		return string(payload[offset : offset+nul])
	}
	return string(payload[offset:])
}

func parseRowDescription(payload []byte) ([]string, []uint32) {
	if len(payload) < 2 {
		return nil, nil
	}
	count := int(binary.BigEndian.Uint16(payload[0:2]))
	cols := make([]string, 0, count)
	oids := make([]uint32, 0, count)
	pos := 2
	for i := 0; i < count && pos < len(payload); i++ {
		nul := bytes.IndexByte(payload[pos:], 0)
		if nul < 0 || pos+nul+1+18 > len(payload) {
			break
		}
		cols = append(cols, string(payload[pos:pos+nul]))
		oidOffset := pos + nul + 1 + 6
		oids = append(oids, binary.BigEndian.Uint32(payload[oidOffset:oidOffset+4]))
		pos += nul + 1 + 18
	}
	return cols, oids
}

func parseDataRow(payload []byte) []*string {
	if len(payload) < 2 {
		return nil
	}
	count := int(binary.BigEndian.Uint16(payload[0:2]))
	row := make([]*string, 0, count)
	pos := 2
	for i := 0; i < count && pos+4 <= len(payload); i++ {
		fieldLen := int32(binary.BigEndian.Uint32(payload[pos : pos+4]))
		pos += 4
		if fieldLen < 0 {
			row = append(row, nil)
			continue
		}
		end := pos + int(fieldLen)
		if end > len(payload) {
			end = len(payload)
		}
		val := string(payload[pos:end])
		row = append(row, &val)
		pos = end
	}
	return row
}

func parseErrorResponse(payload []byte) *PGError {
	pgErr := &PGError{
		Code:     "XX000",
		Message:  "unknown PostgreSQL error",
		Severity: "ERROR",
	}
	pos := 0
	for pos < len(payload) {
		fieldType := payload[pos]
		pos++
		if fieldType == 0 {
			break
		}
		nul := bytes.IndexByte(payload[pos:], 0)
		if nul < 0 {
			break
		}
		val := string(payload[pos : pos+nul])
		pos += nul + 1
		switch fieldType {
		case 'C':
			pgErr.Code = val
		case 'M':
			pgErr.Message = val
		case 'D':
			pgErr.Detail = val
		case 'H':
			pgErr.Hint = val
		case 'S', 'V':
			pgErr.Severity = val
		}
	}
	return pgErr
}
