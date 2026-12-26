package dev.bloodgres

import org.junit.jupiter.api.extension.AfterAllCallback
import org.junit.jupiter.api.extension.BeforeAllCallback
import org.junit.jupiter.api.extension.ExtensionContext
import org.junit.jupiter.api.extension.ParameterContext
import org.junit.jupiter.api.extension.ParameterResolver
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.net.URI
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.attribute.PosixFilePermissions
import java.time.Duration
import java.util.Locale
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.function.Supplier

/** DSL marker preventing accidental nesting inside [Bloodgres.start] configuration blocks. */
@DslMarker
annotation class BloodgresDsl

/**
 * Configuration DSL for [Bloodgres.start]:
 *
 * ```kotlin
 * Bloodgres.start {
 *     inMemory()
 *     database("app")
 * }.use { bg ->
 *     println(bg.jdbcUrl)
 * }
 * ```
 */
@BloodgresDsl
class BloodgresConfig internal constructor() {
    internal var memory: Boolean = true
    internal var dataDirPath: Path? = null
    internal val databases: MutableList<String> = mutableListOf()
    internal var binaryPath: Path? = null
    internal var startupTimeout: Duration = Duration.ofSeconds(15)

    /** Run purely in memory (`bloodgres serve --memory`). */
    fun inMemory() {
        memory = true
        dataDirPath = null
    }

    /** Persist database files (`db.bg` + `wal.bg`) in [path] (`bloodgres serve --dir`). */
    fun dataDir(path: Path) {
        dataDirPath = path
        memory = false
    }

    /** Persist database files (`db.bg` + `wal.bg`) in [path]. */
    fun dataDir(path: String) = dataDir(Path.of(path))

    /** Pre-create [name] on startup (`--db <name>`). The first call sets the primary database. */
    fun database(name: String) {
        require(name.isNotEmpty() && '\u0000' !in name) {
            "database name must be non-empty and must not contain NUL"
        }
        databases += name
    }

    /** Pre-create multiple databases on startup. */
    fun databases(vararg names: String) {
        names.forEach(::database)
    }

    /** Explicit path to the `bloodgres` binary (overrides `BLOODGRES_BIN` and `PATH`). */
    fun binaryPath(path: Path) {
        binaryPath = path
    }

    /** Explicit path to the `bloodgres` binary. */
    fun binaryPath(path: String) = binaryPath(Path.of(path))

    /** Maximum time to wait for `bloodgres serve` to publish its `--ready-file`. */
    fun startupTimeout(timeout: Duration) {
        require(!timeout.isZero && !timeout.isNegative) {
            "startupTimeout must be positive"
        }
        startupTimeout = timeout
    }
}

/**
 * Entry point for launching embedded Bloodgres PostgreSQL-compatible servers from Kotlin.
 */
object Bloodgres {

    /** Starts a Bloodgres server configured via [BloodgresConfig] DSL. */
    fun start(configure: BloodgresConfig.() -> Unit = {}): BloodgresInstance {
        val config = BloodgresConfig().apply(configure)
        return BloodgresInstance.launch(config)
    }

    /** Starts an in-memory Bloodgres server with [database] pre-created. */
    fun inMemory(database: String = "postgres"): BloodgresInstance = start {
        inMemory()
        database(database)
    }

    /** Starts a durable Bloodgres server backed by [dataDir] with [database] pre-created. */
    fun open(dataDir: Path, database: String = "postgres"): BloodgresInstance = start {
        dataDir(dataDir)
        database(database)
    }

    /** Starts a durable Bloodgres server backed by [dataDir] with [database] pre-created. */
    fun open(dataDir: String, database: String = "postgres"): BloodgresInstance =
        open(Path.of(dataDir), database)
}

/**
 * Running `bloodgres serve` instance implementing [AutoCloseable] for Kotlin `.use { ... }`.
 *
 * Gracefully stops via `SIGTERM` (`process.destroy()`) so durable `--dir` databases flush a clean
 * checkpoint on exit.
 */
class BloodgresInstance internal constructor(
    private val process: Process,
    val host: String,
    val port: Int,
    val username: String,
    val password: String,
    val database: String,
    val tcpUrl: String,
    val udsUrl: String,
    val databaseUrl: String,
) : AutoCloseable {

    private val closed = AtomicBoolean(false)
    private val shutdownHook = Thread(::shutdownProcessQuietly, "bloodgres-kotlin-shutdown")

    init {
        try {
            Runtime.getRuntime().addShutdownHook(shutdownHook)
        } catch (_: IllegalStateException) {
            // JVM shutdown already underway.
        }
    }

    /** Standard JDBC PostgreSQL URL for [database]. */
    val jdbcUrl: String
        get() = jdbcUrl(database)

    /** Reactive R2DBC PostgreSQL URL for [database] (`r2dbc-postgresql`). */
    val r2dbcUrl: String
        get() = r2dbcUrl(database)

    /** True if the underlying `bloodgres serve` process is currently running. */
    val isAlive: Boolean
        get() = process.isAlive

    /** JDBC PostgreSQL URL targeting a specific database [db]. */
    fun jdbcUrl(db: String = database): String =
        "jdbc:postgresql://$host:$port/${percentEncodePathSegment(db)}?sslmode=disable"

    /** R2DBC PostgreSQL URL targeting a specific database [db]. */
    fun r2dbcUrl(db: String = database): String =
        "r2dbc:postgresql://$host:$port/${percentEncodePathSegment(db)}?sslMode=disable"

    /** Loopback TCP PostgreSQL URL targeting a specific database [db]. Treat as a secret. */
    fun tcpUrl(db: String = database): String =
        "postgres://${percentEncodePathSegment(username)}:${percentEncodePathSegment(password)}" +
            "@$host:$port/${percentEncodePathSegment(db)}?sslmode=disable"

    /**
     * Spring Boot JDBC datasource properties (`spring.datasource.url`, `username`, `password`,
     * `driver-class-name`) ready for JPA, Hibernate, Flyway, Exposed, or jOOQ.
     */
    fun springProperties(db: String = database): Map<String, String> = mapOf(
        "spring.datasource.url" to jdbcUrl(db),
        "spring.datasource.username" to username,
        "spring.datasource.password" to password,
        "spring.datasource.driver-class-name" to "org.postgresql.Driver",
    )

    /** Spring Boot R2DBC datasource properties (`spring.r2dbc.url`, `username`, `password`). */
    fun r2dbcSpringProperties(db: String = database): Map<String, String> = mapOf(
        "spring.r2dbc.url" to r2dbcUrl(db),
        "spring.r2dbc.username" to username,
        "spring.r2dbc.password" to password,
    )

    /**
     * Registers `spring.datasource.*` into Spring Boot's `@DynamicPropertySource`
     * (`bg.registerDynamicProperties(registry::add)` or trailing lambda).
     */
    fun registerDynamicProperties(register: (name: String, valueSupplier: Supplier<Any>) -> Unit) {
        registerDynamicProperties(database, register)
    }

    /** Registers `spring.datasource.*` for a specific database [db]. */
    fun registerDynamicProperties(
        db: String,
        register: (name: String, valueSupplier: Supplier<Any>) -> Unit,
    ) {
        for ((key, value) in springProperties(db)) {
            register(key, Supplier { value })
        }
    }

    /** Gracefully terminates `bloodgres serve` via `SIGTERM` and waits for exit. */
    override fun close() {
        if (!closed.compareAndSet(false, true)) return
        try {
            Runtime.getRuntime().removeShutdownHook(shutdownHook)
        } catch (_: IllegalStateException) {
            // Shutdown already in progress.
        }
        shutdownProcessQuietly()
    }

    private fun shutdownProcessQuietly() {
        if (!process.isAlive) return
        process.destroy()
        try {
            if (!process.waitFor(SHUTDOWN_GRACE_MS, TimeUnit.MILLISECONDS)) {
                process.destroyForcibly()
                process.waitFor(2_000, TimeUnit.MILLISECONDS)
            }
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
            process.destroyForcibly()
        }
    }

    /** Redacts credentials so logging this instance never exposes [password]. */
    override fun toString(): String =
        "BloodgresInstance(host='$host', port=$port, database='$database', alive=$isAlive)"

    companion object {
        private const val SHUTDOWN_GRACE_MS = 5_000L
        private const val MAX_LOG_BYTES = 16 * 1024

        internal fun launch(config: BloodgresConfig): BloodgresInstance {
            val bin = resolveBinary(config.binaryPath)
            val readyDir = createPrivateTempDir()
            val readyFile = readyDir.resolve("ready.env")

            val cmd = buildList {
                add(bin.toAbsolutePath().toString())
                add("serve")
                val dir = config.dataDirPath
                if (dir != null) {
                    add("--dir")
                    add(dir.toAbsolutePath().toString())
                } else if (config.memory) {
                    add("--memory")
                }
                for (db in config.databases) {
                    add("--db")
                    add(db)
                }
                add("--ready-file")
                add(readyFile.toAbsolutePath().toString())
            }

            val proc = ProcessBuilder(cmd)
                .redirectErrorStream(true)
                .start()

            val collector = BoundedLogCollector(proc.inputStream)
            Thread(collector, "bloodgres-kotlin-drain").apply {
                isDaemon = true
                start()
            }

            var started = false
            try {
                val ready = waitForReadyFile(proc, readyFile, config.startupTimeout, collector)
                val tcpUrl = ready["TCP_URL"]?.takeIf { it.isNotEmpty() }
                    ?: throw IOException("bloodgres ready-file missing TCP_URL")
                val udsUrl = ready["UDS_URL"]?.takeIf { it.isNotEmpty() } ?: tcpUrl
                val databaseUrl = ready["DATABASE_URL"]?.takeIf { it.isNotEmpty() } ?: udsUrl
                val fallbackPort = ready["PORT"]?.toIntOrNull()
                    ?: throw IOException("bloodgres ready-file missing valid PORT")

                val parsed = parseTcpUrl(
                    tcpUrl = tcpUrl,
                    fallbackPort = fallbackPort,
                    fallbackDb = config.databases.firstOrNull() ?: "postgres",
                )

                return BloodgresInstance(
                    process = proc,
                    host = parsed.host,
                    port = parsed.port,
                    username = parsed.username,
                    password = parsed.password,
                    database = parsed.database,
                    tcpUrl = tcpUrl,
                    udsUrl = udsUrl,
                    databaseUrl = databaseUrl,
                ).also { started = true }
            } finally {
                deleteQuietly(readyFile)
                deleteQuietly(readyDir)
                if (!started) {
                    proc.destroyForcibly()
                    try {
                        proc.waitFor(2, TimeUnit.SECONDS)
                    } catch (_: InterruptedException) {
                        Thread.currentThread().interrupt()
                    }
                }
            }
        }

        private fun resolveBinary(explicit: Path?): Path {
            if (explicit != null) {
                if (Files.isRegularFile(explicit) && Files.isExecutable(explicit)) return explicit
                throw IOException("Configured bloodgres binary is not executable: $explicit")
            }

            System.getenv("BLOODGRES_BIN")?.trim()?.takeIf { it.isNotEmpty() }?.let { envPath ->
                val p = Path.of(envPath)
                if (Files.isRegularFile(p) && Files.isExecutable(p)) return p
                throw IOException("BLOODGRES_BIN points to a non-executable path: $p")
            }

            val isWin = System.getProperty("os.name", "").lowercase(Locale.ROOT).contains("win")
            val exe = if (isWin) "bloodgres.exe" else "bloodgres"

            System.getenv("PATH")?.split(File.pathSeparator)?.forEach { entry ->
                if (entry.isNotEmpty()) {
                    val candidate = Path.of(entry, exe)
                    if (Files.isRegularFile(candidate) && Files.isExecutable(candidate)) {
                        return candidate
                    }
                }
            }

            val localFallbacks = listOf(
                Path.of("target", "release", exe),
                Path.of("target", "debug", exe),
                Path.of("..", "..", "target", "release", exe),
                Path.of("..", "..", "target", "debug", exe),
            )
            for (candidate in localFallbacks) {
                if (Files.isRegularFile(candidate) && Files.isExecutable(candidate)) {
                    return candidate.toAbsolutePath().normalize()
                }
            }

            throw IOException(
                "Could not locate 'bloodgres' binary. Set BLOODGRES_BIN, pass binaryPath(...), or add bloodgres to PATH.",
            )
        }

        private fun createPrivateTempDir(): Path = try {
            Files.createTempDirectory(
                "bloodgres-kt-",
                PosixFilePermissions.asFileAttribute(PosixFilePermissions.fromString("rwx------")),
            )
        } catch (_: UnsupportedOperationException) {
            Files.createTempDirectory("bloodgres-kt-")
        }

        private fun waitForReadyFile(
            proc: Process,
            readyFile: Path,
            timeout: Duration,
            collector: BoundedLogCollector,
        ): Map<String, String> {
            val deadline = System.nanoTime() + timeout.toNanos()
            while (System.nanoTime() < deadline) {
                if (Files.isRegularFile(readyFile)) {
                    val text = Files.readString(readyFile, StandardCharsets.UTF_8)
                    val map = parseKeyValues(text)
                    if ("TCP_URL" in map && "PORT" in map) return map
                }
                if (!proc.isAlive) {
                    throw IOException(
                        "bloodgres serve exited prematurely (code=${proc.exitValue()})${formatLogs(collector)}",
                    )
                }
                try {
                    Thread.sleep(10)
                } catch (ie: InterruptedException) {
                    Thread.currentThread().interrupt()
                    throw IOException("Interrupted waiting for bloodgres ready-file", ie)
                }
            }
            throw IOException(
                "Timed out after ${timeout.toMillis()} ms waiting for bloodgres ready-file${formatLogs(collector)}",
            )
        }

        private fun formatLogs(collector: BoundedLogCollector): String {
            val raw = collector.snapshot().trim()
            if (raw.isEmpty()) return ""
            val redacted = raw.replace(Regex("""(postgres://[^:\s]+:)[^@\s]+(@)"""), "$1***$2")
            return "\n--- bloodgres output ---\n$redacted"
        }

        private fun parseKeyValues(content: String): Map<String, String> {
            val map = LinkedHashMap<String, String>()
            for (line in content.lineSequence()) {
                val eq = line.indexOf('=')
                if (eq > 0) {
                    map[line.substring(0, eq).trim()] = line.substring(eq + 1).trim()
                }
            }
            return map
        }

        private data class ParsedTcpUrl(
            val host: String,
            val port: Int,
            val username: String,
            val password: String,
            val database: String,
        )

        private fun parseTcpUrl(
            tcpUrl: String,
            fallbackPort: Int,
            fallbackDb: String,
        ): ParsedTcpUrl {
            val uri = try {
                URI.create(tcpUrl)
            } catch (e: IllegalArgumentException) {
                throw IOException("Invalid TCP_URL emitted by bloodgres", e)
            }
            val host = uri.host ?: "127.0.0.1"
            val port = if (uri.port > 0) uri.port else fallbackPort

            var username = "postgres"
            var password = ""
            val rawUserInfo = uri.rawUserInfo
            if (!rawUserInfo.isNullOrEmpty()) {
                val colon = rawUserInfo.indexOf(':')
                if (colon >= 0) {
                    username = percentDecode(rawUserInfo.substring(0, colon))
                    password = percentDecode(rawUserInfo.substring(colon + 1))
                } else {
                    username = percentDecode(rawUserInfo)
                }
            }

            val rawPath = uri.rawPath
            val db = if (!rawPath.isNullOrEmpty() && rawPath.length > 1) {
                percentDecode(rawPath.substring(1))
            } else {
                fallbackDb
            }
            return ParsedTcpUrl(host, port, username, password, db)
        }

        internal fun percentEncodePathSegment(segment: String): String {
            val bytes = segment.toByteArray(StandardCharsets.UTF_8)
            val sb = StringBuilder(bytes.size)
            for (b in bytes) {
                val c = b.toInt() and 0xFF
                val unreserved = (c in 'A'.code..'Z'.code) ||
                    (c in 'a'.code..'z'.code) ||
                    (c in '0'.code..'9'.code) ||
                    c == '-'.code || c == '.'.code || c == '_'.code || c == '~'.code
                if (unreserved) {
                    sb.append(c.toChar())
                } else {
                    sb.append('%')
                    sb.append(Character.forDigit((c ushr 4) and 0xF, 16).uppercaseChar())
                    sb.append(Character.forDigit(c and 0xF, 16).uppercaseChar())
                }
            }
            return sb.toString()
        }

        private fun percentDecode(encoded: String): String {
            val out = ByteArrayOutputStream(encoded.length)
            var i = 0
            while (i < encoded.length) {
                val ch = encoded[i]
                if (ch == '%' && i + 2 < encoded.length) {
                    val hi = Character.digit(encoded[i + 1], 16)
                    val lo = Character.digit(encoded[i + 2], 16)
                    if (hi >= 0 && lo >= 0) {
                        out.write((hi shl 4) or lo)
                        i += 3
                        continue
                    }
                }
                val bytes = ch.toString().toByteArray(StandardCharsets.UTF_8)
                out.write(bytes)
                i++
            }
            return out.toString(StandardCharsets.UTF_8)
        }

        private fun deleteQuietly(path: Path) {
            try {
                Files.deleteIfExists(path)
            } catch (_: IOException) {
                // Best-effort cleanup.
            }
        }

        private class BoundedLogCollector(private val stream: InputStream) : Runnable {
            private val buffer = ByteArrayOutputStream(1024)

            override fun run() {
                val chunk = ByteArray(1024)
                try {
                    stream.use { input ->
                        while (true) {
                            val n = input.read(chunk)
                            if (n < 0) break
                            synchronized(buffer) {
                                if (buffer.size() < MAX_LOG_BYTES) {
                                    buffer.write(chunk, 0, minOf(n, MAX_LOG_BYTES - buffer.size()))
                                }
                            }
                        }
                    }
                } catch (_: IOException) {
                    // Process closed stdout/stderr.
                }
            }

            fun snapshot(): String = synchronized(buffer) {
                buffer.toString(StandardCharsets.UTF_8)
            }
        }
    }
}

/**
 * Zero-Docker JUnit 5 extension managing a [BloodgresInstance] for a test class.
 *
 * Supports both `@RegisterExtension` and parameter injection of [BloodgresInstance].
 * Call [ensureStarted] from Spring Boot `@DynamicPropertySource` methods (which execute before
 * JUnit's `beforeAll`) so the same instance is wired cleanly and shut down in `afterAll`.
 *
 * ```kotlin
 * class OrdersTest {
 *     companion object {
 *         @JvmField
 *         @RegisterExtension
 *         val bloodgres = BloodgresJUnit5Extension {
 *             inMemory()
 *             database("orders_test")
 *         }
 *     }
 * }
 * ```
 */
class BloodgresJUnit5Extension(
    private val configure: BloodgresConfig.() -> Unit = { inMemory() },
) : BeforeAllCallback, AfterAllCallback, ParameterResolver {

    @Volatile
    private var running: BloodgresInstance? = null

    /** Starts the server lazily if not yet running and returns the active [BloodgresInstance]. */
    @Synchronized
    fun ensureStarted(): BloodgresInstance =
        running ?: Bloodgres.start(configure).also { running = it }

    /** Active [BloodgresInstance], starting lazily if accessed before `beforeAll`. */
    val instance: BloodgresInstance
        get() = ensureStarted()

    val jdbcUrl: String get() = instance.jdbcUrl
    val r2dbcUrl: String get() = instance.r2dbcUrl
    val username: String get() = instance.username
    val password: String get() = instance.password

    fun springProperties(db: String = instance.database): Map<String, String> =
        instance.springProperties(db)

    override fun beforeAll(context: ExtensionContext) {
        ensureStarted()
    }

    @Synchronized
    override fun afterAll(context: ExtensionContext) {
        running?.close()
        running = null
    }

    override fun supportsParameter(
        parameterContext: ParameterContext,
        extensionContext: ExtensionContext,
    ): Boolean = parameterContext.parameter.type == BloodgresInstance::class.java

    override fun resolveParameter(
        parameterContext: ParameterContext,
        extensionContext: ExtensionContext,
    ): Any = ensureStarted()
}
