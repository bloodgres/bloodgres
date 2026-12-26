package dev.bloodgres.examples

import com.zaxxer.hikari.HikariConfig
import com.zaxxer.hikari.HikariDataSource
import dev.bloodgres.Bloodgres
import dev.bloodgres.BloodgresInstance
import dev.bloodgres.BloodgresJUnit5Extension
import io.ktor.server.application.Application
import io.ktor.server.application.ApplicationStopped
import org.jetbrains.exposed.sql.Database
import org.jetbrains.exposed.sql.SchemaUtils
import org.jetbrains.exposed.sql.Table
import org.jetbrains.exposed.sql.insert
import org.jetbrains.exposed.sql.selectAll
import org.jetbrains.exposed.sql.transactions.transaction
import org.jooq.SQLDialect
import org.jooq.impl.DSL
import org.junit.jupiter.api.extension.RegisterExtension
import org.springframework.test.context.DynamicPropertyRegistry
import org.springframework.test.context.DynamicPropertySource
import javax.sql.DataSource

/**
 * Idiomatic Kotlin integration patterns for Bloodgres across:
 * 1. Ktor + JetBrains Exposed + HikariCP
 * 2. Spring Boot Kotlin + `@DynamicPropertySource` + [BloodgresJUnit5Extension]
 * 3. jOOQ type-safe PostgreSQL DSL
 * 4. Reactive R2DBC configuration (Spring WebFlux / R2DBC Kotlin coroutines)
 */
object KtorExposedSpringExamples {

    // -------------------------------------------------------------------------
    // 1. Ktor + JetBrains Exposed + HikariCP
    // -------------------------------------------------------------------------

    object UsersTable : Table("users") {
        val id = long("id").autoIncrement()
        val email = text("email").uniqueIndex()
        val displayName = text("display_name")

        override val primaryKey = PrimaryKey(id)
    }

    /** Creates a HikariCP [HikariDataSource] connected to a running [BloodgresInstance]. */
    fun createHikariDataSource(bg: BloodgresInstance): HikariDataSource {
        val config = HikariConfig().apply {
            jdbcUrl = bg.jdbcUrl
            username = bg.username
            password = bg.password
            driverClassName = "org.postgresql.Driver"
            maximumPoolSize = 8
            isAutoCommit = false
            transactionIsolation = "TRANSACTION_READ_COMMITTED"
        }
        return HikariDataSource(config)
    }

    /**
     * Ktor [Application] module that starts a durable Bloodgres database, binds JetBrains Exposed,
     * and checkpoints cleanly when Ktor stops.
     */
    fun Application.configureBloodgresExposed(dataDir: String = ".bloodgres/ktor"): Database {
        val bg = Bloodgres.start {
            dataDir(dataDir)
            database("ktor_app")
        }
        val dataSource = createHikariDataSource(bg)
        val database = Database.connect(dataSource)

        transaction(database) {
            SchemaUtils.create(UsersTable)
        }

        monitor.subscribe(ApplicationStopped) {
            dataSource.close()
            bg.close()
        }
        return database
    }

    /** Standalone Exposed example using Kotlin `.use {}` automatic cleanup. */
    fun runExposedQuickstart(): List<String> = Bloodgres.start {
        inMemory()
        database("exposed_demo")
    }.use { bg ->
        createHikariDataSource(bg).use { ds ->
            val db = Database.connect(ds)
            transaction(db) {
                SchemaUtils.create(UsersTable)
                UsersTable.insert {
                    it[email] = "ada@bloodgres.dev"
                    it[displayName] = "Ada Lovelace"
                }
                UsersTable.selectAll().map { it[UsersTable.displayName] }
            }
        }
    }

    // -------------------------------------------------------------------------
    // 2. Spring Boot Kotlin + @DynamicPropertySource (Zero Testcontainers)
    // -------------------------------------------------------------------------

    /**
     * Drop-in base class for `@SpringBootTest` / `@DataJpaTest` Kotlin integration tests.
     *
     * Annotate your subclass with `@SpringBootTest` — Bloodgres boots in ~2 ms with zero Docker.
     */
    abstract class SpringBootBloodgresTestBase {
        companion object {
            @JvmField
            @RegisterExtension
            val bloodgres = BloodgresJUnit5Extension {
                inMemory()
                database("spring_kt_app")
            }

            @JvmStatic
            @DynamicPropertySource
            fun registerBloodgres(registry: DynamicPropertyRegistry) {
                bloodgres.ensureStarted().registerDynamicProperties(registry::add)
            }
        }
    }

    // -------------------------------------------------------------------------
    // 3. jOOQ with Bloodgres (SQLDialect.POSTGRES)
    // -------------------------------------------------------------------------

    fun runJooqQuery(dataSource: DataSource): List<String> {
        val dsl = DSL.using(dataSource, SQLDialect.POSTGRES)
        dsl.execute("CREATE EXTENSION IF NOT EXISTS vector")
        dsl.execute(
            """
            CREATE TABLE IF NOT EXISTS articles (
                id BIGSERIAL PRIMARY KEY,
                title TEXT NOT NULL,
                embedding vector(4) NOT NULL
            )
            """.trimIndent(),
        )
        dsl.execute(
            "INSERT INTO articles (title, embedding) VALUES (?, ?::vector)",
            "Kotlin + jOOQ + Bloodgres",
            "[1, 0, 0, 0]",
        )
        return dsl
            .fetch(
                "SELECT title FROM articles ORDER BY embedding <=> ?::vector LIMIT 5",
                "[0.98, 0.02, 0, 0]",
            )
            .getValues("title", String::class.java)
    }

    // -------------------------------------------------------------------------
    // 4. Reactive R2DBC (Spring WebFlux / Coroutines)
    // -------------------------------------------------------------------------

    fun r2dbcPropertiesExample(): Map<String, String> = Bloodgres.start {
        inMemory()
        database("webflux_app")
    }.use { bg ->
        // Yields:
        //   spring.r2dbc.url      = r2dbc:postgresql://127.0.0.1:<port>/webflux_app?sslMode=disable
        //   spring.r2dbc.username = postgres
        //   spring.r2dbc.password = <ephemeral-token>
        bg.r2dbcSpringProperties()
    }
}
