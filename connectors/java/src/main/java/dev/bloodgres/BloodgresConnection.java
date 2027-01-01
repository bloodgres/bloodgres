package dev.bloodgres;

import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.ByteArrayOutputStream;
import java.io.DataInputStream;
import java.io.EOFException;
import java.io.IOException;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/**
 * Pure-Java PostgreSQL v3.0 TCP wire-protocol client with zero external dependencies.
 *
 * <p>Performs the standard Bloodgres loopback TCP handshake:
 * {@code SSLRequest -> 'N'}, {@code StartupMessage},
 * {@code AuthenticationCleartextPassword -> PasswordMessage -> AuthenticationOk -> ReadyForQuery},
 * and supports Simple Query ({@code 'Q'}) execution and out-of-band {@code CancelRequest}.
 */
public final class BloodgresConnection implements AutoCloseable {

    private static final int PROTOCOL_VERSION_3_0 = 196_608;
    private static final int SSL_REQUEST_CODE = 80_877_103;
    private static final int CANCEL_REQUEST_CODE = 80_877_102;
    private static final int MAX_FRAME_BYTES = 256 * 1024 * 1024;
    static final int MAX_OUTBOUND_BYTES = 64 * 1024 * 1024;
    private static final int DEFAULT_TIMEOUT_MS = 30_000;

    private final String host;
    private final int port;
    private final Socket socket;
    private final DataInputStream in;
    private final BufferedOutputStream out;
    private final Map<String, String> serverParameters = new LinkedHashMap<>();

    private volatile int backendPid;
    private volatile int backendSecretKey;
    private volatile boolean hasBackendKeyData;
    private volatile char transactionStatus = 'I';
    private volatile boolean closed;

    private BloodgresConnection(
            String host,
            int port,
            String username,
            String password,
            String database,
            int timeoutMs) throws IOException {
        this.host = Objects.requireNonNull(host, "host");
        this.port = port;
        String safeUser = validateWireString(username != null ? username : "postgres", "username");
        String safePass = validateWireString(password != null ? password : "", "password");
        String safeDb = validateWireString(database != null ? database : "postgres", "database");

        this.socket = new Socket();
        boolean initialized = false;
        try {
            this.socket.setTcpNoDelay(true);
            this.socket.connect(new InetSocketAddress(host, port), timeoutMs);
            this.socket.setSoTimeout(timeoutMs);
            this.in = new DataInputStream(new BufferedInputStream(socket.getInputStream(), 8192));
            this.out = new BufferedOutputStream(socket.getOutputStream(), 8192);
            handshake(safeUser, safePass, safeDb);
            initialized = true;
        } finally {
            if (!initialized) {
                this.closed = true;
                try {
                    socket.close();
                } catch (IOException ignored) {
                    // Best-effort close on failed connect.
                }
            }
        }
    }

    /** Opens a new authenticated PostgreSQL v3.0 TCP connection. */
    public static BloodgresConnection connect(
            String host,
            int port,
            String username,
            String password,
            String database) throws IOException {
        return new BloodgresConnection(host, port, username, password, database, DEFAULT_TIMEOUT_MS);
    }

    /** Opens a new authenticated PostgreSQL v3.0 TCP connection with a custom socket timeout. */
    public static BloodgresConnection connect(
            String host,
            int port,
            String username,
            String password,
            String database,
            int timeoutMs) throws IOException {
        return new BloodgresConnection(host, port, username, password, database, timeoutMs);
    }

    private void handshake(String username, String password, String database) throws IOException {
        // 1. Send SSLRequest (len=8, code=80877103); Bloodgres loopback TCP replies 'N'.
        byte[] sslReq = new byte[8];
        writeInt32(sslReq, 0, 8);
        writeInt32(sslReq, 4, SSL_REQUEST_CODE);
        out.write(sslReq);
        out.flush();

        int sslReply = in.read();
        if (sslReply < 0) {
            throw new EOFException("Server closed connection after SSLRequest");
        }
        if (sslReply != 'N') {
            throw new BloodgresException(
                    "0A000",
                    "Unexpected SSLRequest response byte: " + (char) sslReply + " (" + sslReply + ")");
        }

        // 2. Send StartupMessage (protocol 3.0).
        ByteArrayOutputStream body = new ByteArrayOutputStream(128);
        writeInt32(body, PROTOCOL_VERSION_3_0);
        writeCString(body, "user");
        writeCString(body, username);
        writeCString(body, "database");
        writeCString(body, database);
        writeCString(body, "client_encoding");
        writeCString(body, "UTF8");
        body.write(0);

        byte[] bodyBytes = body.toByteArray();
        if (bodyBytes.length > MAX_OUTBOUND_BYTES - 4) {
            throw new BloodgresException("54000", "StartupMessage exceeds 64 MiB wire limit");
        }
        writeInt32(out, 4 + bodyBytes.length);
        out.write(bodyBytes);
        out.flush();

        // 3. Process Authentication / ParameterStatus / BackendKeyData until ReadyForQuery.
        boolean passwordSent = false;
        while (true) {
            int tag = in.read();
            if (tag < 0) {
                throw new EOFException("Server closed connection during startup handshake");
            }
            byte[] payload = readFramePayload();

            switch (tag) {
                case 'R': { // Authentication*
                    if (payload.length < 4) {
                        throw new BloodgresException("08P01", "Truncated Authentication message");
                    }
                    int authType = readInt32(payload, 0);
                    if (authType == 0) {
                        // AuthenticationOk
                        break;
                    } else if (authType == 3) {
                        // AuthenticationCleartextPassword
                        if (passwordSent) {
                            throw new BloodgresException("28P01", "Server requested password twice");
                        }
                        sendPassword(password);
                        passwordSent = true;
                        break;
                    } else {
                        throw new BloodgresException(
                                "0A000",
                                "Unsupported PostgreSQL authentication method: " + authType);
                    }
                }
                case 'S': { // ParameterStatus
                    parseParameterStatus(payload);
                    break;
                }
                case 'K': { // BackendKeyData
                    if (payload.length < 8) {
                        throw new BloodgresException("08P01", "Truncated BackendKeyData message");
                    }
                    this.backendPid = readInt32(payload, 0);
                    this.backendSecretKey = readInt32(payload, 4);
                    this.hasBackendKeyData = true;
                    break;
                }
                case 'N': { // NoticeResponse
                    break;
                }
                case 'E': { // ErrorResponse
                    throw parseErrorResponse(payload);
                }
                case 'Z': { // ReadyForQuery
                    if (payload.length < 1) {
                        throw new BloodgresException("08P01", "Truncated ReadyForQuery message");
                    }
                    this.transactionStatus = (char) payload[0];
                    return;
                }
                default:
                    // Ignore unknown startup info frames safely.
                    break;
            }
        }
    }

    private void sendPassword(String password) throws IOException {
        byte[] pwBytes = password.getBytes(StandardCharsets.UTF_8);
        if (pwBytes.length > MAX_OUTBOUND_BYTES - 5) {
            throw new BloodgresException("54000", "PasswordMessage exceeds 64 MiB wire limit");
        }
        out.write('p');
        writeInt32(out, 4 + pwBytes.length + 1);
        out.write(pwBytes);
        out.write(0);
        out.flush();
    }

    /**
     * Executes a SQL statement (or semicolon-separated batch) using the PostgreSQL Simple Query
     * protocol and returns the final {@link QueryResult}.
     *
     * <p>For non-fatal errors, the connection drains through {@code ReadyForQuery} before throwing
     * {@link BloodgresException} so the session stays synchronized for subsequent queries. On socket
     * I/O errors, timeouts, framing errors ({@code 08P01}), or {@code FATAL}/{@code PANIC} errors,
     * the connection is immediately invalidated and closed so no caller can read stale frames.
     *
     * <p>{@code COPY ... FROM STDIN} is not supported: it is aborted, and fails with SQLSTATE
     * {@code 57014}.
     */
    public synchronized QueryResult query(String sql) throws IOException {
        ensureOpen();
        Objects.requireNonNull(sql, "sql");
        validateWireString(sql, "sql");

        byte[] sqlBytes = sql.getBytes(StandardCharsets.UTF_8);
        if (sqlBytes.length > MAX_OUTBOUND_BYTES - 5) {
            throw new BloodgresException("54000", "Query exceeds 64 MiB wire limit");
        }

        List<String> columns = new ArrayList<>();
        List<Integer> typeOids = new ArrayList<>();
        List<List<String>> rows = new ArrayList<>();
        String commandTag = "";
        BloodgresException pendingError = null;
        boolean synchronizedReady = false;

        try {
            out.write('Q');
            writeInt32(out, 4 + sqlBytes.length + 1);
            out.write(sqlBytes);
            out.write(0);
            out.flush();

            while (true) {
                int tag;
                try {
                    tag = in.read();
                } catch (EOFException eof) {
                    if (pendingError != null) {
                        throw pendingError;
                    }
                    throw eof;
                }
                if (tag < 0) {
                    if (pendingError != null) {
                        throw pendingError;
                    }
                    throw new EOFException("Server closed connection before ReadyForQuery");
                }

                byte[] payload = readFramePayload();
                switch (tag) {
                    case 'T': { // RowDescription
                        columns = new ArrayList<>();
                        typeOids = new ArrayList<>();
                        rows = new ArrayList<>();
                        parseRowDescription(payload, columns, typeOids);
                        break;
                    }
                    case 'D': { // DataRow
                        rows.add(parseDataRow(payload));
                        break;
                    }
                    case 'C': { // CommandComplete
                        commandTag = readCString(payload, 0);
                        break;
                    }
                    case 'I': { // EmptyQueryResponse
                        commandTag = "";
                        break;
                    }
                    case 'S': { // ParameterStatus
                        parseParameterStatus(payload);
                        break;
                    }
                    case 'N': { // NoticeResponse
                        break;
                    }
                    case 'E': { // ErrorResponse
                        BloodgresException err = parseErrorResponse(payload);
                        if (pendingError == null) {
                            pendingError = err;
                        }
                        if (isFatalSeverity(err.severity())) {
                            throw pendingError;
                        }
                        break;
                    }
                    case 'G': { // CopyInResponse
                        // There is no data to send, and the server would wait for it.
                        sendCopyFail("COPY FROM STDIN is not supported by this connector");
                        break;
                    }
                    case 'Z': { // ReadyForQuery
                        if (payload.length < 1) {
                            throw new BloodgresException("08P01", "Truncated ReadyForQuery message");
                        }
                        this.transactionStatus = (char) payload[0];
                        synchronizedReady = true;
                        if (pendingError != null) {
                            throw pendingError;
                        }
                        return new QueryResult(columns, typeOids, rows, commandTag);
                    }
                    default:
                        break;
                }
            }
        } catch (IOException | RuntimeException ex) {
            if (!synchronizedReady || (pendingError != null && isFatalSeverity(pendingError.severity()))) {
                abortConnection();
            }
            throw ex;
        }
    }

    private void sendCopyFail(String reason) throws IOException {
        byte[] bytes = reason.getBytes(StandardCharsets.UTF_8);
        out.write('f');
        writeInt32(out, 4 + bytes.length + 1);
        out.write(bytes);
        out.write(0);
        out.flush();
    }

    /** Executes a SQL statement and returns the PostgreSQL {@code CommandComplete} tag. */
    public String execute(String sql) throws IOException {
        return query(sql).commandTag();
    }

    /**
     * Sends an out-of-band PostgreSQL {@code CancelRequest} on a separate loopback TCP socket
     * using this connection's {@link #backendPid()} and {@link #backendSecretKey()}.
     */
    public void cancelQuery() throws IOException {
        if (!hasBackendKeyData) {
            throw new IllegalStateException("BackendKeyData not received; cannot send CancelRequest");
        }
        try (Socket cancelSocket = new Socket()) {
            cancelSocket.setTcpNoDelay(true);
            cancelSocket.connect(new InetSocketAddress(host, port), 5_000);
            cancelSocket.setSoTimeout(5_000);
            byte[] frame = new byte[16];
            writeInt32(frame, 0, 16);
            writeInt32(frame, 4, CANCEL_REQUEST_CODE);
            writeInt32(frame, 8, backendPid);
            writeInt32(frame, 12, backendSecretKey);
            cancelSocket.getOutputStream().write(frame);
            cancelSocket.getOutputStream().flush();
        }
    }

    /** Backend process/session identifier received in {@code BackendKeyData}. */
    public int backendPid() {
        return backendPid;
    }

    /** Backend cancellation secret received in {@code BackendKeyData}. */
    public int backendSecretKey() {
        return backendSecretKey;
    }

    /** Current transaction indicator ({@code 'I'} idle, {@code 'T'} in transaction, {@code 'E'} failed). */
    public char transactionStatus() {
        return transactionStatus;
    }

    /** Immutable snapshot of {@code ParameterStatus} pairs reported by the server. */
    public synchronized Map<String, String> serverParameters() {
        return Collections.unmodifiableMap(new LinkedHashMap<>(serverParameters));
    }

    /** Returns {@code true} if this connection has been closed or invalidated. */
    public boolean isClosed() {
        return closed;
    }

    @Override
    public synchronized void close() throws IOException {
        if (closed) {
            return;
        }
        closed = true;
        try {
            out.write('X');
            writeInt32(out, 4);
            out.flush();
        } catch (IOException ignored) {
            // Connection may already be closed by peer.
        } finally {
            socket.close();
        }
    }

    private void abortConnection() {
        closed = true;
        try {
            socket.close();
        } catch (IOException ignored) {
            // Best-effort abort close.
        }
    }

    private void ensureOpen() {
        if (closed) {
            throw new IllegalStateException("BloodgresConnection is closed");
        }
    }

    private static boolean isFatalSeverity(String severity) {
        return "FATAL".equalsIgnoreCase(severity) || "PANIC".equalsIgnoreCase(severity);
    }

    static String validateWireString(String value, String label) {
        if (value.indexOf('\0') >= 0) {
            throw new BloodgresException(
                    "22021",
                    "Embedded NUL byte not permitted in PostgreSQL " + label);
        }
        return value;
    }

    private byte[] readFramePayload() throws IOException {
        int len = in.readInt();
        if (len < 4 || len > MAX_FRAME_BYTES) {
            throw new BloodgresException("08P01", "Invalid PostgreSQL message length: " + len);
        }
        byte[] payload = new byte[len - 4];
        in.readFully(payload);
        return payload;
    }

    private void parseParameterStatus(byte[] payload) {
        int nul = indexOfZero(payload, 0);
        if (nul < 0) {
            return;
        }
        String key = new String(payload, 0, nul, StandardCharsets.UTF_8);
        String value = readCString(payload, nul + 1);
        serverParameters.put(key, value);
    }

    static void parseRowDescription(
            byte[] payload,
            List<String> columns,
            List<Integer> typeOids) {
        if (payload.length < 2) {
            throw new BloodgresException("08P01", "Truncated RowDescription header");
        }
        int count = readUInt16(payload, 0);
        int pos = 2;
        for (int i = 0; i < count; i++) {
            int nul = indexOfZero(payload, pos);
            if (nul < 0 || payload.length - (nul + 1) < 18) {
                throw new BloodgresException("08P01", "Truncated RowDescription field at index " + i);
            }
            columns.add(new String(payload, pos, nul - pos, StandardCharsets.UTF_8));
            int typeOid = readInt32(payload, nul + 1 + 6);
            typeOids.add(typeOid);
            pos = nul + 1 + 18;
        }
    }

    static List<String> parseDataRow(byte[] payload) {
        if (payload.length < 2) {
            throw new BloodgresException("08P01", "Truncated DataRow header");
        }
        int count = readUInt16(payload, 0);
        List<String> row = new ArrayList<>(count);
        int pos = 2;
        for (int i = 0; i < count; i++) {
            if (payload.length - pos < 4) {
                throw new BloodgresException("08P01", "Truncated DataRow field header at column " + i);
            }
            int fieldLen = readInt32(payload, pos);
            pos += 4;
            if (fieldLen == -1) {
                row.add(null);
            } else if (fieldLen < -1 || fieldLen > payload.length - pos) {
                throw new BloodgresException(
                        "08P01",
                        "Invalid DataRow field length " + fieldLen + " at column " + i);
            } else {
                row.add(new String(payload, pos, fieldLen, StandardCharsets.UTF_8));
                pos += fieldLen;
            }
        }
        return row;
    }

    static BloodgresException parseErrorResponse(byte[] payload) {
        String sqlState = "XX000";
        String message = "Unknown PostgreSQL error";
        String detail = null;
        String hint = null;
        String severity = "ERROR";
        boolean sawNonLocalizedSeverity = false;

        int pos = 0;
        while (pos < payload.length) {
            byte fieldType = payload[pos++];
            if (fieldType == 0) {
                break;
            }
            int nul = indexOfZero(payload, pos);
            if (nul < 0) {
                break;
            }
            String val = new String(payload, pos, nul - pos, StandardCharsets.UTF_8);
            pos = nul + 1;
            switch (fieldType) {
                case 'C':
                    sqlState = val;
                    break;
                case 'M':
                    message = val;
                    break;
                case 'D':
                    detail = val;
                    break;
                case 'H':
                    hint = val;
                    break;
                case 'V':
                    severity = val;
                    sawNonLocalizedSeverity = true;
                    break;
                case 'S':
                    if (!sawNonLocalizedSeverity) {
                        severity = val;
                    }
                    break;
                default:
                    break;
            }
        }
        return new BloodgresException(sqlState, message, detail, hint, severity);
    }

    private static int indexOfZero(byte[] buf, int start) {
        for (int i = start; i < buf.length; i++) {
            if (buf[i] == 0) {
                return i;
            }
        }
        return -1;
    }

    private static String readCString(byte[] buf, int offset) {
        if (offset >= buf.length) {
            return "";
        }
        int nul = indexOfZero(buf, offset);
        int end = nul >= 0 ? nul : buf.length;
        return new String(buf, offset, end - offset, StandardCharsets.UTF_8);
    }

    private static int readUInt16(byte[] buf, int offset) {
        return ((buf[offset] & 0xFF) << 8) | (buf[offset + 1] & 0xFF);
    }

    private static int readInt32(byte[] buf, int offset) {
        return ((buf[offset] & 0xFF) << 24)
                | ((buf[offset + 1] & 0xFF) << 16)
                | ((buf[offset + 2] & 0xFF) << 8)
                | (buf[offset + 3] & 0xFF);
    }

    private static void writeInt32(byte[] buf, int offset, int value) {
        buf[offset] = (byte) (value >>> 24);
        buf[offset + 1] = (byte) (value >>> 16);
        buf[offset + 2] = (byte) (value >>> 8);
        buf[offset + 3] = (byte) value;
    }

    private static void writeInt32(ByteArrayOutputStream out, int value) {
        out.write((value >>> 24) & 0xFF);
        out.write((value >>> 16) & 0xFF);
        out.write((value >>> 8) & 0xFF);
        out.write(value & 0xFF);
    }

    private static void writeInt32(BufferedOutputStream out, int value) throws IOException {
        out.write((value >>> 24) & 0xFF);
        out.write((value >>> 16) & 0xFF);
        out.write((value >>> 8) & 0xFF);
        out.write(value & 0xFF);
    }

    private static void writeCString(ByteArrayOutputStream out, String value) {
        byte[] bytes = value.getBytes(StandardCharsets.UTF_8);
        out.write(bytes, 0, bytes.length);
        out.write(0);
    }
}
