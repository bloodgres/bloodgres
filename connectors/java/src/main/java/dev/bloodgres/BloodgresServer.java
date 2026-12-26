package dev.bloodgres;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.nio.file.FileVisitResult;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.SimpleFileVisitor;
import java.nio.file.attribute.BasicFileAttributes;
import java.nio.file.attribute.PosixFilePermissions;
import java.time.Duration;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Objects;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;

/**
 * Zero-dependency {@link AutoCloseable} lifecycle manager for a {@code bloodgres serve} process.
 *
 * <p>Starts {@code bloodgres serve --ready-file <path>}, parses {@code UDS_URL}, {@code TCP_URL},
 * {@code DATABASE_URL}, and {@code PORT}, deletes the temporary ready-file immediately so credentials
 * are not left on disk, and exposes JDBC / PostgreSQL connection accessors plus a pure-Java PG v3.0
 * client ({@link #connect()}).
 */
public final class BloodgresServer implements AutoCloseable {

    private static final Duration DEFAULT_STARTUP_TIMEOUT = Duration.ofSeconds(15);
    private static final long SHUTDOWN_GRACE_MS = 5_000;
    private static final int MAX_LOG_BYTES = 16 * 1024;

    private final Process process;
    private final String host;
    private final int port;
    private final String username;
    private final String password;
    private final String database;
    private final String tcpUrl;
    private final String udsUrl;
    private final String databaseUrl;
    private final AtomicBoolean closed = new AtomicBoolean(false);
    private final Thread shutdownHook;

    private BloodgresServer(
            Process process,
            String host,
            int port,
            String username,
            String password,
            String database,
            String tcpUrl,
            String udsUrl,
            String databaseUrl) {
        this.process = process;
        this.host = host;
        this.port = port;
        this.username = username;
        this.password = password;
        this.database = database;
        this.tcpUrl = tcpUrl;
        this.udsUrl = udsUrl;
        this.databaseUrl = databaseUrl;
        this.shutdownHook = new Thread(this::shutdownProcessQuietly, "bloodgres-shutdown");
        try {
            Runtime.getRuntime().addShutdownHook(this.shutdownHook);
        } catch (IllegalStateException ignored) {
            // JVM is already shutting down.
        }
    }

    /** Starts an in-memory Bloodgres server with default database {@code "postgres"}. */
    public static BloodgresServer inMemory() throws IOException {
        return builder().inMemory().start();
    }

    /** Starts an in-memory Bloodgres server with the requested primary database pre-created. */
    public static BloodgresServer inMemory(String database) throws IOException {
        return builder().inMemory().database(database).start();
    }

    /** Starts a durable Bloodgres server backed by {@code dataDir}. */
    public static BloodgresServer open(Path dataDir) throws IOException {
        return builder().dataDir(dataDir).start();
    }

    /** Starts a durable Bloodgres server backed by {@code dataDir} with {@code database} pre-created. */
    public static BloodgresServer open(Path dataDir, String database) throws IOException {
        return builder().dataDir(dataDir).database(database).start();
    }

    /** Creates a fluent builder for configuring {@link BloodgresServer}. */
    public static Builder builder() {
        return new Builder();
    }

    /** JDBC connection URL pointing at the authenticated loopback TCP listener. */
    public String jdbcUrl() {
        return jdbcUrl(database);
    }

    /** JDBC connection URL for a specific database on this server. */
    public String jdbcUrl(String dbName) {
        Objects.requireNonNull(dbName, "dbName");
        return "jdbc:postgresql://" + host + ":" + port + "/" + percentEncodePathSegment(dbName)
                + "?sslmode=disable";
    }

    /** JDBC / PostgreSQL username (always {@code "postgres"}). */
    public String jdbcUsername() {
        return username;
    }

    /** Randomly generated per-instance loopback TCP authentication token. */
    public String jdbcPassword() {
        return password;
    }

    /** Full loopback TCP PostgreSQL URL including credentials. Treat as a secret. */
    public String tcpUrl() {
        return tcpUrl;
    }

    /** Loopback TCP PostgreSQL URL targeting a specific database. */
    public String tcpUrl(String dbName) {
        Objects.requireNonNull(dbName, "dbName");
        return "postgres://" + percentEncodePathSegment(username) + ":"
                + percentEncodePathSegment(password) + "@" + host + ":" + port + "/"
                + percentEncodePathSegment(dbName) + "?sslmode=disable";
    }

    /** Preferred Unix domain socket URL (on Unix; equal to {@link #tcpUrl()} on Windows). */
    public String udsUrl() {
        return udsUrl;
    }

    /** Default {@code DATABASE_URL} emitted by {@code bloodgres serve}. */
    public String databaseUrl() {
        return databaseUrl;
    }

    /** Bound ephemeral loopback TCP port. */
    public int port() {
        return port;
    }

    /** Bound loopback host ({@code "127.0.0.1"}). */
    public String host() {
        return host;
    }

    /** Primary database name. */
    public String database() {
        return database;
    }

    /** Returns {@code true} if the backing {@code bloodgres} process is currently alive. */
    public boolean isAlive() {
        return process.isAlive();
    }

    /** Opens a pure-Java PostgreSQL v3.0 TCP connection to the primary database. */
    public BloodgresConnection connect() throws IOException {
        return connect(database);
    }

    /** Opens a pure-Java PostgreSQL v3.0 TCP connection to {@code dbName}. */
    public BloodgresConnection connect(String dbName) throws IOException {
        return BloodgresConnection.connect(host, port, username, password, dbName);
    }

    /**
     * Gracefully stops the {@code bloodgres serve} process via {@link Process#destroy()}
     * ({@code SIGTERM} on Unix, allowing durable databases to checkpoint cleanly) and waits
     * for process termination before returning.
     */
    @Override
    public void close() {
        if (!closed.compareAndSet(false, true)) {
            return;
        }
        try {
            Runtime.getRuntime().removeShutdownHook(shutdownHook);
        } catch (IllegalStateException ignored) {
            // Shutdown already in progress.
        }
        shutdownProcessQuietly();
    }

    private void shutdownProcessQuietly() {
        if (!process.isAlive()) {
            return;
        }
        // destroy() sends SIGTERM on POSIX so `bloodgres serve --dir` checkpoints cleanly.
        process.destroy();
        try {
            if (!process.waitFor(SHUTDOWN_GRACE_MS, TimeUnit.MILLISECONDS)) {
                process.destroyForcibly();
                process.waitFor(2_000, TimeUnit.MILLISECONDS);
            }
        } catch (InterruptedException ie) {
            Thread.currentThread().interrupt();
            process.destroyForcibly();
        }
    }

    /** Redacts credentials so logging a server handle never leaks {@link #jdbcPassword()}. */
    @Override
    public String toString() {
        return "BloodgresServer{host='" + host + "', port=" + port
                + ", database='" + database + "', alive=" + isAlive() + "}";
    }

    // --- Fluent Builder ---

    public static final class Builder {
        private boolean memory = true;
        private Path dataDir;
        private final List<String> databases = new ArrayList<>();
        private Path binaryPath;
        private Duration startupTimeout = DEFAULT_STARTUP_TIMEOUT;

        private Builder() {}

        public Builder inMemory() {
            this.memory = true;
            this.dataDir = null;
            return this;
        }

        public Builder dataDir(Path dataDir) {
            this.dataDir = Objects.requireNonNull(dataDir, "dataDir");
            this.memory = false;
            return this;
        }

        public Builder database(String database) {
            Objects.requireNonNull(database, "database");
            if (database.isEmpty() || database.indexOf('\0') >= 0) {
                throw new IllegalArgumentException("database name must be non-empty and must not contain NUL");
            }
            this.databases.add(database);
            return this;
        }

        public Builder databases(List<String> dbs) {
            Objects.requireNonNull(dbs, "dbs");
            for (String db : dbs) {
                database(db);
            }
            return this;
        }

        public Builder binaryPath(Path binaryPath) {
            this.binaryPath = binaryPath;
            return this;
        }

        public Builder startupTimeout(Duration timeout) {
            Objects.requireNonNull(timeout, "timeout");
            if (timeout.isZero() || timeout.isNegative()) {
                throw new IllegalArgumentException("startupTimeout must be positive");
            }
            this.startupTimeout = timeout;
            return this;
        }

        public BloodgresServer start() throws IOException {
            Path resolvedBin = resolveBinary(binaryPath);
            Path readyDir = createPrivateTempDir();
            Path readyFile = readyDir.resolve("ready.env");

            List<String> command = new ArrayList<>();
            command.add(resolvedBin.toAbsolutePath().toString());
            command.add("serve");
            if (dataDir != null) {
                command.add("--dir");
                command.add(dataDir.toAbsolutePath().toString());
            } else if (memory) {
                command.add("--memory");
            }
            for (String db : databases) {
                command.add("--db");
                command.add(db);
            }
            command.add("--ready-file");
            command.add(readyFile.toAbsolutePath().toString());

            ProcessBuilder pb = new ProcessBuilder(command);
            pb.redirectErrorStream(true);

            Process proc = null;
            boolean started = false;
            try {
                proc = pb.start();
                BoundedLogCollector logCollector = new BoundedLogCollector(proc.getInputStream());
                Thread drainer = new Thread(logCollector, "bloodgres-output-drain");
                drainer.setDaemon(true);
                drainer.start();

                Map<String, String> ready = waitForReadyFile(proc, readyFile, startupTimeout, logCollector);
                String tcpUrl = requireKey(ready, "TCP_URL");
                String udsUrl = ready.getOrDefault("UDS_URL", tcpUrl);
                String databaseUrl = ready.getOrDefault("DATABASE_URL", udsUrl);
                int port = parsePort(ready, tcpUrl);

                ParsedTcpUrl parsed = parseTcpUrl(tcpUrl, port, databases.isEmpty() ? "postgres" : databases.get(0));
                BloodgresServer server = new BloodgresServer(
                        proc,
                        parsed.host,
                        parsed.port,
                        parsed.username,
                        parsed.password,
                        parsed.database,
                        tcpUrl,
                        udsUrl,
                        databaseUrl);
                started = true;
                return server;
            } finally {
                if (!started && proc != null) {
                    proc.destroyForcibly();
                    try {
                        proc.waitFor(2, TimeUnit.SECONDS);
                    } catch (InterruptedException ie) {
                        Thread.currentThread().interrupt();
                    }
                }
                deleteRecursiveQuietly(readyDir);
            }
        }
    }

    // --- Helpers ---

    private static Path resolveBinary(Path explicitPath) throws IOException {
        if (explicitPath != null) {
            if (Files.isRegularFile(explicitPath) && Files.isExecutable(explicitPath)) {
                return explicitPath;
            }
            throw new IOException("Configured bloodgres binary is not executable: " + explicitPath);
        }

        String envBin = System.getenv("BLOODGRES_BIN");
        if (envBin != null && !envBin.isBlank()) {
            Path p = Path.of(envBin.trim());
            if (Files.isRegularFile(p) && Files.isExecutable(p)) {
                return p;
            }
            throw new IOException("BLOODGRES_BIN points to a non-executable path: " + p);
        }

        boolean isWindows = System.getProperty("os.name", "")
                .toLowerCase(Locale.ROOT)
                .contains("win");
        String exeName = isWindows ? "bloodgres.exe" : "bloodgres";

        String pathEnv = System.getenv("PATH");
        if (pathEnv != null && !pathEnv.isEmpty()) {
            for (String entry : pathEnv.split(File.pathSeparator)) {
                if (entry.isEmpty()) {
                    continue;
                }
                Path candidate = Path.of(entry, exeName);
                if (Files.isRegularFile(candidate) && Files.isExecutable(candidate)) {
                    return candidate;
                }
            }
        }

        Path[] localFallbacks = new Path[] {
            Path.of("target", "release", exeName),
            Path.of("target", "debug", exeName),
            Path.of("..", "..", "target", "release", exeName),
            Path.of("..", "..", "target", "debug", exeName)
        };
        for (Path candidate : localFallbacks) {
            if (Files.isRegularFile(candidate) && Files.isExecutable(candidate)) {
                return candidate.toAbsolutePath().normalize();
            }
        }

        throw new IOException(
                "Could not locate 'bloodgres' binary. Set BLOODGRES_BIN, pass binaryPath(...), "
                        + "or add bloodgres to PATH.");
    }

    private static Path createPrivateTempDir() throws IOException {
        try {
            return Files.createTempDirectory(
                    "bloodgres-java-",
                    PosixFilePermissions.asFileAttribute(PosixFilePermissions.fromString("rwx------")));
        } catch (UnsupportedOperationException ignored) {
            return Files.createTempDirectory("bloodgres-java-");
        }
    }

    private static Map<String, String> waitForReadyFile(
            Process proc,
            Path readyFile,
            Duration timeout,
            BoundedLogCollector logCollector) throws IOException {
        long deadlineNanos = System.nanoTime() + timeout.toNanos();
        while (System.nanoTime() - deadlineNanos < 0) {
            if (Files.isRegularFile(readyFile)) {
                try {
                    String content = Files.readString(readyFile, StandardCharsets.UTF_8);
                    Map<String, String> parsed = parseKeyValues(content);
                    if (parsed.containsKey("TCP_URL") && parsed.containsKey("PORT")) {
                        return parsed;
                    }
                } catch (IOException ignored) {
                    // Retry transient read errors during atomic rename or AV scan.
                }
            }
            if (!proc.isAlive()) {
                int exitCode = proc.exitValue();
                throw new IOException(
                        "bloodgres serve exited prematurely with code " + exitCode
                                + formatProcessLogs(logCollector));
            }
            try {
                Thread.sleep(10);
            } catch (InterruptedException ie) {
                Thread.currentThread().interrupt();
                throw new IOException("Interrupted while waiting for bloodgres ready-file", ie);
            }
        }
        throw new IOException(
                "Timed out after " + timeout.toMillis() + " ms waiting for bloodgres ready-file"
                        + formatProcessLogs(logCollector));
    }

    private static String formatProcessLogs(BoundedLogCollector logCollector) {
        String logs = logCollector.snapshot().trim();
        if (logs.isEmpty()) {
            return "";
        }
        // Redact any TCP_URL password if printed to stdout.
        String sanitized = logs.replaceAll("(postgres://[^:\\s]+:)[^@\\s]+(@)", "$1***$2");
        return "\n--- bloodgres output ---\n" + sanitized;
    }

    static Map<String, String> parseKeyValues(String content) {
        Map<String, String> map = new LinkedHashMap<>();
        for (String line : content.split("\\r?\\n")) {
            int eq = line.indexOf('=');
            if (eq > 0) {
                String key = line.substring(0, eq).trim();
                String value = line.substring(eq + 1).trim();
                map.put(key, value);
            }
        }
        return map;
    }

    private static String requireKey(Map<String, String> map, String key) throws IOException {
        String value = map.get(key);
        if (value == null || value.isEmpty()) {
            throw new IOException("bloodgres ready-file missing required key: " + key);
        }
        return value;
    }

    private static int parsePort(Map<String, String> ready, String tcpUrl) throws IOException {
        String portStr = ready.get("PORT");
        if (portStr != null && !portStr.isEmpty()) {
            try {
                int parsed = Integer.parseInt(portStr);
                if (parsed >= 1 && parsed <= 65_535) {
                    return parsed;
                }
                throw new IOException("Out-of-range PORT in ready-file: " + parsed);
            } catch (NumberFormatException nfe) {
                throw new IOException("Invalid PORT in ready-file: " + portStr, nfe);
            }
        }
        int uriPort = URI.create(tcpUrl).getPort();
        if (uriPort < 1 || uriPort > 65_535) {
            throw new IOException("Could not determine valid TCP port from ready-file");
        }
        return uriPort;
    }

    static ParsedTcpUrl parseTcpUrl(String tcpUrl, int fallbackPort, String fallbackDb) throws IOException {
        URI uri;
        try {
            uri = URI.create(tcpUrl);
        } catch (IllegalArgumentException e) {
            throw new IOException("Invalid TCP_URL emitted by bloodgres", e);
        }

        String host = uri.getHost() != null ? uri.getHost() : "127.0.0.1";
        int port = uri.getPort() > 0 ? uri.getPort() : fallbackPort;
        if (port < 1 || port > 65_535) {
            throw new IOException("Out-of-range TCP port in TCP_URL: " + port);
        }

        String username = "postgres";
        String password = "";
        String rawUserInfo = uri.getRawUserInfo();
        if (rawUserInfo != null && !rawUserInfo.isEmpty()) {
            int colon = rawUserInfo.indexOf(':');
            if (colon >= 0) {
                username = percentDecode(rawUserInfo.substring(0, colon));
                password = percentDecode(rawUserInfo.substring(colon + 1));
            } else {
                username = percentDecode(rawUserInfo);
            }
        }

        String rawPath = uri.getRawPath();
        String db = fallbackDb;
        if (rawPath != null && rawPath.length() > 1) {
            db = percentDecode(rawPath.substring(1));
        }
        return new ParsedTcpUrl(host, port, username, password, db);
    }

    static String percentEncodePathSegment(String segment) {
        byte[] bytes = segment.getBytes(StandardCharsets.UTF_8);
        StringBuilder out = new StringBuilder(bytes.length);
        for (byte b : bytes) {
            int c = b & 0xFF;
            if ((c >= 'A' && c <= 'Z')
                    || (c >= 'a' && c <= 'z')
                    || (c >= '0' && c <= '9')
                    || c == '-' || c == '.' || c == '_' || c == '~') {
                out.append((char) c);
            } else {
                out.append('%');
                out.append(Character.toUpperCase(Character.forDigit((c >>> 4) & 0xF, 16)));
                out.append(Character.toUpperCase(Character.forDigit(c & 0xF, 16)));
            }
        }
        return out.toString();
    }

    static String percentDecode(String encoded) {
        ByteArrayOutputStream out = new ByteArrayOutputStream(encoded.length());
        int runStart = 0;
        int len = encoded.length();
        for (int i = 0; i < len; ) {
            if (encoded.charAt(i) == '%' && i + 2 < len) {
                int hi = Character.digit(encoded.charAt(i + 1), 16);
                int lo = Character.digit(encoded.charAt(i + 2), 16);
                if (hi >= 0 && lo >= 0) {
                    if (i > runStart) {
                        byte[] utf8 = encoded.substring(runStart, i).getBytes(StandardCharsets.UTF_8);
                        out.write(utf8, 0, utf8.length);
                    }
                    out.write((hi << 4) | lo);
                    i += 3;
                    runStart = i;
                    continue;
                }
            }
            i++;
        }
        if (runStart < len) {
            byte[] utf8 = encoded.substring(runStart).getBytes(StandardCharsets.UTF_8);
            out.write(utf8, 0, utf8.length);
        }
        return new String(out.toByteArray(), StandardCharsets.UTF_8);
    }

    private static void deleteRecursiveQuietly(Path root) {
        if (root == null || !Files.exists(root)) {
            return;
        }
        try {
            Files.walkFileTree(root, new SimpleFileVisitor<Path>() {
                @Override
                public FileVisitResult visitFile(Path file, BasicFileAttributes attrs) {
                    try {
                        Files.deleteIfExists(file);
                    } catch (IOException ignored) {
                        // Best-effort cleanup.
                    }
                    return FileVisitResult.CONTINUE;
                }

                @Override
                public FileVisitResult postVisitDirectory(Path dir, IOException exc) {
                    try {
                        Files.deleteIfExists(dir);
                    } catch (IOException ignored) {
                        // Best-effort cleanup.
                    }
                    return FileVisitResult.CONTINUE;
                }
            });
        } catch (IOException ignored) {
            // Best-effort cleanup.
        }
    }

    static final class ParsedTcpUrl {
        final String host;
        final int port;
        final String username;
        final String password;
        final String database;

        ParsedTcpUrl(String host, int port, String username, String password, String database) {
            this.host = host;
            this.port = port;
            this.username = username;
            this.password = password;
            this.database = database;
        }
    }

    private static final class BoundedLogCollector implements Runnable {
        private final InputStream stream;
        private final ByteArrayOutputStream buffer = new ByteArrayOutputStream(1024);

        BoundedLogCollector(InputStream stream) {
            this.stream = stream;
        }

        @Override
        public void run() {
            byte[] chunk = new byte[1024];
            try (InputStream in = stream) {
                int n;
                while ((n = in.read(chunk)) >= 0) {
                    synchronized (buffer) {
                        if (buffer.size() < MAX_LOG_BYTES) {
                            int remaining = MAX_LOG_BYTES - buffer.size();
                            buffer.write(chunk, 0, Math.min(n, remaining));
                        }
                    }
                }
            } catch (IOException ignored) {
                // Stream closed on process exit.
            }
        }

        String snapshot() {
            synchronized (buffer) {
                return new String(buffer.toByteArray(), StandardCharsets.UTF_8);
            }
        }
    }
}
