package dev.bloodgres

import org.junit.jupiter.api.io.TempDir
import java.nio.file.Path
import java.sql.Connection
import java.sql.DriverManager
import java.sql.SQLException
import java.util.function.Supplier
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertTrue

/** Live tests against the `bloodgres` binary of `BLOODGRES_BIN` or `PATH`, through pgjdbc. */
class BloodgresTest {

    private fun BloodgresInstance.connect(db: String = database, secret: String = password): Connection =
        DriverManager.getConnection(jdbcUrl(db), username, secret)

    private fun Connection.run(sql: String) {
        createStatement().use { it.execute(sql) }
    }

    private fun Connection.scalar(sql: String): String? =
        createStatement().use { st ->
            st.executeQuery(sql).use { rs ->
                assertTrue(rs.next(), "no row from: $sql")
                rs.getString(1)
            }
        }

    @Test
    fun `in-memory server answers over JDBC and hides its password`() {
        val bg = Bloodgres.inMemory("kotlin_app")
        bg.use {
            assertTrue(bg.isAlive)
            assertEquals("kotlin_app", bg.database)
            assertTrue(bg.port in 1..65_535)
            assertTrue(bg.password.isNotEmpty())
            assertFalse(bg.password in bg.toString())
            bg.connect().use { c ->
                assertEquals("kotlin_app", c.scalar("SELECT current_database()"))
                assertEquals("2", c.scalar("SELECT 1 + 1"))
            }
            val error = assertFailsWith<SQLException> { bg.connect(secret = "wrong-password").close() }
            assertEquals("28P01", error.sqlState)
        }
        assertFalse(bg.isAlive, "close() must stop the server")
    }

    @Test
    fun `transactions, jsonb and pgvector`() {
        Bloodgres.inMemory().use { bg ->
            bg.connect().use { c ->
                c.run("CREATE EXTENSION IF NOT EXISTS vector")
                c.run("CREATE TABLE docs (id BIGSERIAL PRIMARY KEY, meta JSONB NOT NULL, embedding vector(3) NOT NULL)")
                c.prepareStatement("INSERT INTO docs (meta, embedding) VALUES (?::jsonb, ?::vector)").use { st ->
                    for ((title, embedding) in listOf("near" to "[1,0,0]", "far" to "[0,0,1]")) {
                        st.setString(1, """{"title":"$title"}""")
                        st.setString(2, embedding)
                        assertEquals(1, st.executeUpdate())
                    }
                }
                c.autoCommit = false
                c.run("DELETE FROM docs")
                c.rollback()
                c.autoCommit = true
                assertEquals("2", c.scalar("SELECT count(*) FROM docs"))
                assertEquals(
                    "near",
                    c.scalar("SELECT meta->>'title' FROM docs ORDER BY embedding <=> '[0.9,0.1,0]'::vector LIMIT 1"),
                )
            }
        }
    }

    @Test
    fun `several databases are separate`() {
        Bloodgres.start {
            inMemory()
            databases("first", "my second db")
        }.use { bg ->
            assertEquals("first", bg.database)
            bg.connect("first").use { it.run("CREATE TABLE only_in_first (id INT)") }
            bg.connect("my second db").use { c ->
                assertEquals("my second db", c.scalar("SELECT current_database()"))
                val error = assertFailsWith<SQLException> { c.run("SELECT * FROM only_in_first") }
                assertEquals("42P01", error.sqlState)
            }
        }
    }

    @Test
    fun `a data directory survives a restart`(@TempDir dir: Path) {
        Bloodgres.open(dir, "durable").use { bg ->
            bg.connect().use { c ->
                c.run("CREATE TABLE notes (body TEXT NOT NULL)")
                c.run("INSERT INTO notes VALUES ('persisted')")
            }
        }
        Bloodgres.open(dir, "durable").use { bg ->
            bg.connect().use { assertEquals("persisted", it.scalar("SELECT body FROM notes")) }
        }
    }

    @Test
    fun `Spring properties carry the connection`() {
        Bloodgres.inMemory("spring_app").use { bg ->
            val registered = mutableMapOf<String, Supplier<Any>>()
            bg.registerDynamicProperties { name, value -> registered[name] = value }
            assertEquals(bg.springProperties(), registered.mapValues { it.value.get() })
            assertEquals(bg.jdbcUrl, registered.getValue("spring.datasource.url").get())
            assertTrue(bg.r2dbcSpringProperties().getValue("spring.r2dbc.url").startsWith("r2dbc:postgresql://"))
        }
    }

    @Test
    fun `configuration errors are reported`() {
        assertFailsWith<IllegalArgumentException> { Bloodgres.start { database("nul\u0000name") } }
        assertFailsWith<java.io.IOException> { Bloodgres.start { binaryPath("/no/such/bloodgres") } }
    }

    @Test
    fun `percent encoding round trips`() {
        val name = "my app/\uD83D\uDE80 100%"
        assertEquals("my%20app%2F%F0%9F%9A%80%20100%25", BloodgresInstance.percentEncodePathSegment(name))
        assertEquals(name, BloodgresInstance.percentDecode(BloodgresInstance.percentEncodePathSegment(name)))
    }
}
