package dev.bloodgres.junit5

import dev.bloodgres.Bloodgres
import dev.bloodgres.BloodgresConfig
import dev.bloodgres.BloodgresInstance
import org.junit.jupiter.api.extension.AfterAllCallback
import org.junit.jupiter.api.extension.BeforeAllCallback
import org.junit.jupiter.api.extension.ExtensionContext
import org.junit.jupiter.api.extension.ParameterContext
import org.junit.jupiter.api.extension.ParameterResolver

/**
 * Zero-Docker JUnit 5 extension managing a per-test-class [BloodgresInstance].
 *
 * Lives in its own `dev.bloodgres.junit5` package so production code importing `dev.bloodgres.*`
 * never requires JUnit 5 on the runtime classpath.
 *
 * Note for Spring Boot `@SpringBootTest` suites with a shared base class: because Spring caches
 * `ApplicationContext` across subclasses, use a JVM-lifetime shared `Bloodgres.start { ... }`
 * (cleaned up automatically by its JVM shutdown hook) rather than stopping the server in
 * `afterAll()` after the first subclass completes. Use [BloodgresJUnit5Extension] for isolated
 * per-class test suites (plain JUnit 5, Ktor `testApplication`, Exposed, jOOQ, or `@DirtiesContext`).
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
