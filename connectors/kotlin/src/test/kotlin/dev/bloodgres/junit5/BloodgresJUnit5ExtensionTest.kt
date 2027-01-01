package dev.bloodgres.junit5

import dev.bloodgres.BloodgresInstance
import org.junit.jupiter.api.extension.RegisterExtension
import java.sql.DriverManager
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertSame

class BloodgresJUnit5ExtensionTest {

    companion object {
        @JvmField
        @RegisterExtension
        val bloodgres = BloodgresJUnit5Extension {
            inMemory()
            database("orders_test")
        }
    }

    @Test
    fun `the instance is injected and shared`(instance: BloodgresInstance) {
        assertSame(bloodgres.instance, instance)
        DriverManager.getConnection(bloodgres.jdbcUrl, bloodgres.username, bloodgres.password).use { c ->
            c.createStatement().executeQuery("SELECT current_database()").use { rs ->
                rs.next()
                assertEquals("orders_test", rs.getString(1))
            }
        }
    }
}
