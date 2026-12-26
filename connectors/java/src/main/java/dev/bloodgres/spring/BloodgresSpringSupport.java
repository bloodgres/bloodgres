package dev.bloodgres.spring;

import dev.bloodgres.BloodgresServer;

import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Objects;
import java.util.function.BiConsumer;
import java.util.function.Supplier;

/**
 * Zero-Testcontainers Spring Boot integration helpers for {@link BloodgresServer}.
 *
 * <p>Requires zero compile-time Spring Framework dependencies and wires directly into Spring Boot's
 * {@code @DynamicPropertySource} for Spring Data JPA, Hibernate, Flyway, Liquibase, and Spring JDBC:
 *
 * <pre>{@code
 * @SpringBootTest
 * class OrderRepositoryTest {
 *     static final BloodgresServer BLOODGRES = startBloodgres();
 *
 *     private static BloodgresServer startBloodgres() {
 *         try {
 *             return BloodgresServer.inMemory("app");
 *         } catch (IOException e) {
 *             throw new UncheckedIOException(e);
 *         }
 *     }
 *
 *     @DynamicPropertySource
 *     static void configureDatasource(DynamicPropertyRegistry registry) {
 *         BloodgresSpringSupport.registerDynamicProperties(BLOODGRES, registry::add);
 *     }
 * }
 * }</pre>
 */
public final class BloodgresSpringSupport {

    public static final String POSTGRES_DRIVER_CLASS = "org.postgresql.Driver";
    public static final String PROP_DATASOURCE_URL = "spring.datasource.url";
    public static final String PROP_DATASOURCE_USERNAME = "spring.datasource.username";
    public static final String PROP_DATASOURCE_PASSWORD = "spring.datasource.password";
    public static final String PROP_DATASOURCE_DRIVER = "spring.datasource.driver-class-name";

    private final BloodgresServer server;
    private final String database;

    public BloodgresSpringSupport(BloodgresServer server) {
        this(server, Objects.requireNonNull(server, "server").database());
    }

    public BloodgresSpringSupport(BloodgresServer server, String database) {
        this.server = Objects.requireNonNull(server, "server");
        this.database = Objects.requireNonNull(database, "database");
    }

    /**
     * Returns standard Spring Boot datasource properties for {@code server}'s primary database:
     * {@code spring.datasource.url}, {@code spring.datasource.username},
     * {@code spring.datasource.password}, and {@code spring.datasource.driver-class-name}.
     */
    public static Map<String, String> springProperties(BloodgresServer server) {
        Objects.requireNonNull(server, "server");
        return springProperties(server, server.database());
    }

    /** Returns standard Spring Boot datasource properties targeting a specific database. */
    public static Map<String, String> springProperties(BloodgresServer server, String database) {
        Objects.requireNonNull(server, "server");
        Objects.requireNonNull(database, "database");
        Map<String, String> props = new LinkedHashMap<>(4);
        props.put(PROP_DATASOURCE_URL, server.jdbcUrl(database));
        props.put(PROP_DATASOURCE_USERNAME, server.jdbcUsername());
        props.put(PROP_DATASOURCE_PASSWORD, server.jdbcPassword());
        props.put(PROP_DATASOURCE_DRIVER, POSTGRES_DRIVER_CLASS);
        return Collections.unmodifiableMap(props);
    }

    /** Returns Spring Boot Flyway datasource properties aligned with {@code server}. */
    public static Map<String, String> flywayProperties(BloodgresServer server) {
        Objects.requireNonNull(server, "server");
        Map<String, String> props = new LinkedHashMap<>(4);
        props.put("spring.flyway.enabled", "true");
        props.put("spring.flyway.url", server.jdbcUrl());
        props.put("spring.flyway.user", server.jdbcUsername());
        props.put("spring.flyway.password", server.jdbcPassword());
        return Collections.unmodifiableMap(props);
    }

    /**
     * Registers {@code spring.datasource.*} properties onto any {@code DynamicPropertyRegistry::add}
     * compatible {@link BiConsumer}.
     */
    public static void registerDynamicProperties(
            BloodgresServer server,
            BiConsumer<String, Supplier<Object>> registry) {
        Objects.requireNonNull(server, "server");
        registerDynamicProperties(server, server.database(), registry);
    }

    /**
     * Registers {@code spring.datasource.*} properties for {@code database} onto any
     * {@code DynamicPropertyRegistry::add} compatible {@link BiConsumer}.
     */
    public static void registerDynamicProperties(
            BloodgresServer server,
            String database,
            BiConsumer<String, Supplier<Object>> registry) {
        Objects.requireNonNull(server, "server");
        Objects.requireNonNull(database, "database");
        Objects.requireNonNull(registry, "registry");
        Map<String, String> props = springProperties(server, database);
        for (Map.Entry<String, String> entry : props.entrySet()) {
            String value = entry.getValue();
            registry.accept(entry.getKey(), () -> value);
        }
    }

    /** Instance helper matching {@code support.registerDynamicProperties(registry::add)}. */
    public void registerDynamicProperties(BiConsumer<String, Supplier<Object>> registry) {
        registerDynamicProperties(server, database, registry);
    }

    /** Instance helper returning {@link #springProperties(BloodgresServer, String)}. */
    public Map<String, String> springProperties() {
        return springProperties(server, database);
    }
}
