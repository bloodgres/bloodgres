package bloodgres

import (
	"context"
	"errors"
	"os"
	"runtime"
	"strings"
	"testing"
)

func TestParseKeyValuesAndTCPURL(t *testing.T) {
	raw := strings.Join([]string{
		"UDS_URL=postgres://postgres@localhost:54321/my%20app?host=/tmp/bg-1234&sslmode=disable",
		"TCP_URL=postgres://postgres:deadbeef0123456789abcdef01234567@127.0.0.1:54321/my%20app?sslmode=disable",
		"DATABASE_URL=postgres://postgres@localhost:54321/my%20app?host=/tmp/bg-1234&sslmode=disable",
		"PORT=54321",
	}, "\n")

	kv := parseKeyValues(raw)
	if kv["PORT"] != "54321" {
		t.Fatalf("expected PORT=54321, got %q", kv["PORT"])
	}

	parsed, err := parseTCPURL(kv["TCP_URL"], 54321, "postgres")
	if err != nil {
		t.Fatalf("parseTCPURL failed: %v", err)
	}
	if parsed.host != "127.0.0.1" || parsed.port != 54321 {
		t.Fatalf("unexpected host/port: %+v", parsed)
	}
	if parsed.username != "postgres" || parsed.password != "deadbeef0123456789abcdef01234567" {
		t.Fatalf("unexpected credentials parsed")
	}
	if parsed.database != "my app" {
		t.Fatalf("expected decoded database 'my app', got %q", parsed.database)
	}

	// Regression for #19: redactURLs must redact ALL postgres:// URLs on the same line.
	combined := "UDS=" + kv["UDS_URL"] + " TCP=" + kv["TCP_URL"]
	redacted := redactURLs(combined)
	if strings.Contains(redacted, parsed.password) {
		t.Fatalf("redactURLs leaked password when preceded by UDS URL: %s", redacted)
	}
	if !strings.Contains(redacted, "postgres://postgres:***@127.0.0.1:54321/") {
		t.Fatalf("expected redacted TCP URL placeholder, got: %s", redacted)
	}
}

func TestUDSDSNQuotingAndInjectionGuard(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("UDSDSN falls back to TCPURL on Windows")
	}
	// Regression for #3: libpq values must be single-quoted with \\ and \' escaped.
	srv := &Server{
		socketDir: `/tmp/bg dir/o'clock\1`,
		port:      54321,
		username:  "postgres",
		database:  `my 'app'\db sslmode=require`,
		tcpURL:    "postgres://postgres:secret@127.0.0.1:54321/db?sslmode=disable",
	}
	got := srv.UDSDSN()
	want := `host='/tmp/bg dir/o\'clock\\1' port=54321 user='postgres' dbname='my \'app\'\\db sslmode=require' sslmode=disable`
	if got != want {
		t.Fatalf("UDSDSN quoting mismatch:\n got: %s\nwant: %s", got, want)
	}
}

func TestWireParsingAndValidationGuards(t *testing.T) {
	// Regression for #12: 0x7fffffff overflow, -2 negative len, and truncation -> 08P01.
	badCases := [][]byte{
		{0, 1, 0x7f, 0xff, 0xff, 0xff, 'a'},
		{0, 1, 0xff, 0xff, 0xff, 0xfe},
		{0, 1, 0, 0, 0, 10, 'h', 'i'},
	}
	for i, tc := range badCases {
		_, err := parseDataRow(tc)
		var pgErr *PGError
		if !errors.As(err, &pgErr) || pgErr.Code != "08P01" {
			t.Fatalf("case %d: expected PGError 08P01, got %v", i, err)
		}
	}

	// Valid NULL (-1) + value.
	row, err := parseDataRow([]byte{0, 2, 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 2, 'o', 'k'})
	if err != nil || len(row) != 2 || row[0] != nil || row[1] == nil || *row[1] != "ok" {
		t.Fatalf("unexpected valid DataRow decode: row=%v err=%v", row, err)
	}

	// Truncated RowDescription -> 08P01.
	if _, _, err := parseRowDescription([]byte{0, 1, 'x', 0, 0, 0, 0, 0}); err == nil {
		t.Fatal("expected 08P01 on truncated RowDescription")
	}

	// Regression for #9: embedded NUL rejected in query / startup / password.
	for _, fn := range []func() error{
		func() error { _, e := encodeSimpleQuery("SELECT 'a'\x00; SELECT 'b'"); return e },
		func() error { _, e := encodeStartupMessage("pg\x00x", "app"); return e },
		func() error { _, e := encodePasswordMessage("pw\x00x"); return e },
	} {
		var pgErr *PGError
		if err := fn(); !errors.As(err, &pgErr) || pgErr.Code != "22021" {
			t.Fatalf("expected PGError 22021 for embedded NUL, got %v", err)
		}
	}

	// Regression for #25: 'V' non-localized severity takes precedence over later 'S'.
	errPayload := []byte("VFATAL\x00SFEHLER\x00C28P01\x00Mauth failed\x00\x00")
	parsedErr := parseErrorResponse(errPayload)
	if parsedErr.Severity != "FATAL" || parsedErr.Code != "28P01" {
		t.Fatalf("expected Severity=FATAL Code=28P01, got %+v", parsedErr)
	}

	// Regression for #19: pre-cancelled ctx fails immediately before spawning.
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := Start(ctx, Options{}); !errors.Is(err, context.Canceled) {
		t.Fatalf("expected context.Canceled on pre-cancelled Start, got %v", err)
	}
}

func TestCollectDatabasesValidation(t *testing.T) {
	dbs, err := collectDatabases("app", []string{"app", "analytics"})
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if len(dbs) != 2 || dbs[0] != "app" || dbs[1] != "analytics" {
		t.Fatalf("unexpected db list: %v", dbs)
	}

	if _, err := collectDatabases("bad\x00name", nil); err == nil {
		t.Fatal("expected error for database name containing NUL")
	}
}

// requireBinary skips the test if there is no bloodgres binary. If BLOODGRES_BIN names one, as in
// CI, an unusable binary is a failure instead.
func requireBinary(t *testing.T) {
	t.Helper()
	if _, err := resolveBinary(""); err != nil {
		if os.Getenv("BLOODGRES_BIN") != "" {
			t.Fatal(err)
		}
		t.Skipf("bloodgres binary unavailable in this environment: %v", err)
	}
}

func TestLiveServerIntegration(t *testing.T) {
	requireBinary(t)

	srv := NewTestServer(t, Options{Database: "go_app"})
	if srv.Port() < 1 || srv.Port() > 65535 {
		t.Fatalf("expected valid port, got %d", srv.Port())
	}
	if srv.Database() != "go_app" {
		t.Fatalf("expected database go_app, got %q", srv.Database())
	}
	if strings.Contains(srv.String(), srv.Password()) {
		t.Fatalf("Server.String() leaked password: %s", srv.String())
	}
	if srv.PgxDSN() != srv.TCPURL() {
		t.Fatalf("expected PgxDSN == TCPURL")
	}

	ctx := context.Background()
	conn, err := srv.Connect(ctx)
	if err != nil {
		t.Fatalf("Connect failed: %v", err)
	}
	defer conn.Close()

	// Wrong password must fail with SQLSTATE 28P01.
	badConn, err := DialPG(ctx, srv.Host(), srv.Port(), srv.Username(), "wrong-secret", srv.Database())
	if err == nil {
		_ = badConn.Close()
		t.Fatal("expected wrong password to fail")
	}
	var pgErr *PGError
	if !errors.As(err, &pgErr) || pgErr.Code != "28P01" {
		t.Fatalf("expected PGError 28P01, got %v", err)
	}

	// DDL, JSONB, pgvector HNSW, and transaction rollback.
	if _, err := conn.Exec("CREATE EXTENSION IF NOT EXISTS vector"); err != nil {
		t.Fatalf("CREATE EXTENSION vector: %v", err)
	}
	if _, err := conn.Exec(`
		CREATE TABLE docs (
			id BIGSERIAL PRIMARY KEY,
			meta JSONB NOT NULL,
			embedding vector(4) NOT NULL
		);
		CREATE INDEX docs_hnsw ON docs USING hnsw (embedding vector_cosine_ops);
	`); err != nil {
		t.Fatalf("DDL failed: %v", err)
	}
	if _, err := conn.Exec(`
		INSERT INTO docs (meta, embedding) VALUES
			('{"title":"Go pgx"}', '[1, 0, 0, 0]'),
			('{"title":"Go GORM"}', '[0.9, 0.1, 0, 0]'),
			('{"title":"Unrelated"}', '[0, 0, 1, 0]')
	`); err != nil {
		t.Fatalf("INSERT failed: %v", err)
	}

	res, err := conn.Query(`
		SELECT meta->>'title' AS title
		FROM docs
		ORDER BY embedding <=> '[0.98, 0.02, 0, 0]'::vector
		LIMIT 1
	`)
	if err != nil {
		t.Fatalf("HNSW query failed: %v", err)
	}
	top, err := res.Scalar()
	if err != nil || top != "Go pgx" {
		t.Fatalf("expected top match 'Go pgx', got %q (err=%v)", top, err)
	}

	// statement_timeout -> SQLSTATE 57014, followed by healthy recovery.
	if _, err := conn.Exec("SET statement_timeout = '25ms'"); err != nil {
		t.Fatalf("SET statement_timeout: %v", err)
	}
	pgErr = nil
	_, err = conn.Query("SELECT count(*) FROM generate_series(1, 10000) a, generate_series(1, 10000) b")
	if !errors.As(err, &pgErr) || pgErr.Code != "57014" {
		t.Fatalf("expected statement_timeout 57014, got %v", err)
	}
	if _, err := conn.Exec("SET statement_timeout = '0'"); err != nil {
		t.Fatalf("reset statement_timeout: %v", err)
	}
	okRes, err := conn.Query("SELECT 42")
	if err != nil {
		t.Fatalf("recovery query failed: %v", err)
	}
	if val, _ := okRes.Scalar(); val != "42" {
		t.Fatalf("expected 42, got %q", val)
	}

	// COPY FROM STDIN fails instead of waiting for data, and the connection goes on.
	if _, err := conn.Exec("CREATE TABLE tcopy (a INT)"); err != nil {
		t.Fatalf("CREATE TABLE tcopy: %v", err)
	}
	for _, sql := range []string{
		"COPY tcopy FROM STDIN",
		"SELECT repeat('x', 10000); COPY tcopy FROM STDIN; SELECT 1",
	} {
		pgErr = nil
		if _, err := conn.Query(sql); !errors.As(err, &pgErr) || pgErr.Code != "57014" {
			t.Fatalf("%s: expected 57014, got %v", sql, err)
		}
		res, err := conn.Query("SELECT 123 + count(*) FROM tcopy")
		if err != nil {
			t.Fatalf("query after COPY: %v", err)
		}
		if val, _ := res.Scalar(); val != "123" {
			t.Fatalf("expected 123, got %q", val)
		}
	}
}

func TestDurableDirectoryReopen(t *testing.T) {
	requireBinary(t)

	dir := t.TempDir()
	ctx := context.Background()

	first, err := Start(ctx, Options{DataDir: dir, Database: "durable_go"})
	if err != nil {
		t.Fatalf("first Start: %v", err)
	}
	c1, err := first.Connect(ctx)
	if err != nil {
		_ = first.Close()
		t.Fatalf("first Connect: %v", err)
	}
	if _, err := c1.Exec("CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT NOT NULL)"); err != nil {
		t.Fatalf("CREATE TABLE: %v", err)
	}
	if _, err := c1.Exec("INSERT INTO kv VALUES ('lang', 'go')"); err != nil {
		t.Fatalf("INSERT: %v", err)
	}
	_ = c1.Close()
	if err := first.Close(); err != nil {
		t.Fatalf("first Close: %v", err)
	}

	second, err := Start(ctx, Options{DataDir: dir, Database: "durable_go"})
	if err != nil {
		t.Fatalf("second Start: %v", err)
	}
	defer second.Close()

	c2, err := second.Connect(ctx)
	if err != nil {
		t.Fatalf("second Connect: %v", err)
	}
	defer c2.Close()

	res, err := c2.Query("SELECT v FROM kv WHERE k = 'lang'")
	if err != nil {
		t.Fatalf("SELECT after reopen: %v", err)
	}
	if got, _ := res.Scalar(); got != "go" {
		t.Fatalf("expected persisted value 'go', got %q", got)
	}
}
