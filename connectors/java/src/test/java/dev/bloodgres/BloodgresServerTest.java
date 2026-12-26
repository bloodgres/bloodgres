package dev.bloodgres;

import dev.bloodgres.spring.BloodgresSpringSupport;

import java.io.IOException;
import java.nio.file.FileVisitResult;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.SimpleFileVisitor;
import java.nio.file.attribute.BasicFileAttributes;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.function.Supplier;

/**
 * End-to-end live verification suite for the Java 11+ &amp; Spring Boot Bloodgres connector.
 *
 * <p>Compiles and runs with zero external JARs using {@code javac --release 11} and {@code java},
 * exercising DDL, transactions, JSONB, {@code pgvector} HNSW, {@code statement_timeout} ({@code 57014}),
 * authentication rejection ({@code 28P01}), durable directory reopen, and {@link BloodgresSpringSupport}.
 */
public final class BloodgresServerTest {

    private static int passed = 0;

    public static void main(String[] args) throws Exception {
        testInMemoryMetadataAndAuth();
        testDdlTransactionsAndSavepoints();
        testJsonbOperators();
        testPgvectorHnsw();
        testStatementTimeout57014();
        testOutOfBandCancelRequest();
        testDurableDirectoryReopen();
        testSpringBootSupport();

        System.out.println("ALL " + passed + " JAVA BLOODGRES TESTS PASSED");
    }

    private static void testInMemoryMetadataAndAuth() throws Exception {
        try (BloodgresServer server = BloodgresServer.inMemory("java_app")) {
            assertTrue(server.isAlive(), "server must be alive");
            assertTrue(server.port() > 0, "port must be positive");
            assertEquals("127.0.0.1", server.host(), "host");
            assertEquals("postgres", server.jdbcUsername(), "jdbcUsername");
            assertTrue(!server.jdbcPassword().isEmpty(), "jdbcPassword must be non-empty");
            assertEquals("java_app", server.database(), "database");
            assertTrue(
                    server.jdbcUrl().startsWith("jdbc:postgresql://127.0.0.1:" + server.port() + "/java_app"),
                    "jdbcUrl format: " + server.jdbcUrl());
            assertTrue(server.tcpUrl().contains(server.jdbcPassword()), "tcpUrl carries token");
            assertTrue(!server.udsUrl().isEmpty(), "udsUrl non-empty");
            assertTrue(
                    !server.toString().contains(server.jdbcPassword()),
                    "toString must redact password");

            try (BloodgresConnection conn = server.connect()) {
                QueryResult res = conn.query("SELECT 1 + 1 AS sum, current_database() AS db");
                assertEquals(List.of("sum", "db"), res.columns(), "column names");
                assertEquals("2", res.rows().get(0).get(0), "1 + 1");
                assertEquals("java_app", res.rows().get(0).get(1), "current_database()");
                assertTrue(conn.backendPid() != 0, "backendPid populated from BackendKeyData");
            }

            // Wrong password must raise BloodgresException with SQLSTATE 28P01.
            boolean rejected = false;
            try (BloodgresConnection badConn = BloodgresConnection.connect(
                    server.host(),
                    server.port(),
                    server.jdbcUsername(),
                    "definitely-wrong-password",
                    server.database())) {
                badConn.execute("SELECT 1");
                throw new AssertionError("Expected wrong password to fail with 28P01");
            } catch (BloodgresException ex) {
                assertEquals("28P01", ex.sqlState(), "wrong password SQLSTATE");
                rejected = true;
            }
            assertTrue(rejected, "wrong password must be rejected");
        }
        pass("testInMemoryMetadataAndAuth");
    }

    private static void testDdlTransactionsAndSavepoints() throws Exception {
        try (BloodgresServer server = BloodgresServer.inMemory("tx_app");
             BloodgresConnection conn = server.connect()) {
            conn.execute("CREATE TABLE accounts (id INT PRIMARY KEY, owner TEXT NOT NULL, balance NUMERIC(10, 2) NOT NULL)");
            conn.execute("INSERT INTO accounts VALUES (1, 'Ada', 100.00), (2, 'Grace', 50.00)");

            // Committed transfer.
            conn.execute("BEGIN");
            assertEquals('T', conn.transactionStatus(), "transactionStatus in tx");
            conn.execute("UPDATE accounts SET balance = balance - 25.50 WHERE id = 1");
            conn.execute("UPDATE accounts SET balance = balance + 25.50 WHERE id = 2");
            conn.execute("COMMIT");
            assertEquals('I', conn.transactionStatus(), "transactionStatus after commit");

            // Rolled-back transfer + savepoint partial rollback.
            conn.execute("BEGIN");
            conn.execute("UPDATE accounts SET balance = balance + 10.00 WHERE id = 1");
            conn.execute("SAVEPOINT sp1");
            conn.execute("UPDATE accounts SET balance = balance - 999.00 WHERE id = 2");
            conn.execute("ROLLBACK TO SAVEPOINT sp1");
            conn.execute("COMMIT");

            QueryResult res = conn.query("SELECT id, owner, balance::text FROM accounts ORDER BY id");
            assertEquals(2, res.rowCount(), "account count");
            assertEquals("84.50", res.rows().get(0).get(2), "Ada balance");
            assertEquals("75.50", res.rows().get(1).get(2), "Grace balance");

            // Full rollback leaves state intact.
            conn.execute("BEGIN");
            conn.execute("DELETE FROM accounts");
            conn.execute("ROLLBACK");
            assertEquals("2", conn.query("SELECT count(*) FROM accounts").scalar(), "count after rollback");
        }
        pass("testDdlTransactionsAndSavepoints");
    }

    private static void testJsonbOperators() throws Exception {
        try (BloodgresServer server = BloodgresServer.inMemory("jsonb_app");
             BloodgresConnection conn = server.connect()) {
            conn.execute("CREATE TABLE events (id BIGSERIAL PRIMARY KEY, payload JSONB NOT NULL)");
            conn.execute(
                    "INSERT INTO events (payload) VALUES "
                            + "('{\"kind\":\"order\",\"total\":42,\"tags\":[\"vip\",\"fast\"]}'),"
                            + "('{\"kind\":\"refund\",\"total\":10,\"tags\":[\"support\"]}')");

            QueryResult filtered = conn.query(
                    "SELECT payload->>'kind' AS kind, (payload->>'total')::int AS total "
                            + "FROM events WHERE payload @> '{\"tags\":[\"vip\"]}'::jsonb");
            assertEquals(1, filtered.rowCount(), "jsonb @> match count");
            Map<String, String> row = filtered.rowsAsMaps().get(0);
            assertEquals("order", row.get("kind"), "jsonb ->> kind");
            assertEquals("42", row.get("total"), "jsonb ->> total");

            String updated = conn.query(
                    "SELECT jsonb_set(payload, '{total}', '99'::jsonb)->>'total' "
                            + "FROM events WHERE payload->>'kind' = 'order'")
                    .scalar();
            assertEquals("99", updated, "jsonb_set result");
        }
        pass("testJsonbOperators");
    }

    private static void testPgvectorHnsw() throws Exception {
        try (BloodgresServer server = BloodgresServer.inMemory("vec_app");
             BloodgresConnection conn = server.connect()) {
            conn.execute("CREATE EXTENSION IF NOT EXISTS vector");
            conn.execute("CREATE TABLE docs (id BIGSERIAL PRIMARY KEY, title TEXT NOT NULL, embedding vector(4) NOT NULL)");
            conn.execute("CREATE INDEX docs_emb_hnsw ON docs USING hnsw (embedding vector_cosine_ops)");
            conn.execute(
                    "INSERT INTO docs (title, embedding) VALUES "
                            + "('PostgreSQL Internals', '[1, 0, 0, 0]'),"
                            + "('Embedded Databases', '[0.95, 0.05, 0, 0]'),"
                            + "('Frontend CSS', '[0, 0, 1, 0]'),"
                            + "('Distributed Consensus', '[0, 1, 0, 0]')");

            QueryResult hits = conn.query(
                    "SELECT title FROM docs ORDER BY embedding <=> '[0.98, 0.02, 0, 0]'::vector LIMIT 2");
            assertEquals(2, hits.rowCount(), "HNSW top-2 count");
            assertEquals("PostgreSQL Internals", hits.rows().get(0).get(0), "top-1 nearest doc");
            assertEquals("Embedded Databases", hits.rows().get(1).get(0), "top-2 nearest doc");
        }
        pass("testPgvectorHnsw");
    }

    private static void testStatementTimeout57014() throws Exception {
        try (BloodgresServer server = BloodgresServer.inMemory("timeout_app");
             BloodgresConnection conn = server.connect()) {
            conn.execute("SET statement_timeout = '25ms'");

            boolean timedOut = false;
            try {
                conn.query("SELECT count(*) FROM generate_series(1, 10000) a, generate_series(1, 10000) b");
                throw new AssertionError("Expected statement_timeout to cancel slow query with 57014");
            } catch (BloodgresException ex) {
                assertEquals("57014", ex.sqlState(), "statement_timeout SQLSTATE");
                timedOut = true;
            }
            assertTrue(timedOut, "statement_timeout must raise 57014");

            // Connection must remain synchronized and usable after 57014.
            conn.execute("SET statement_timeout = '0'");
            assertEquals("42", conn.query("SELECT 42").scalar(), "healthy query after 57014");
        }
        pass("testStatementTimeout57014");
    }

    private static void testOutOfBandCancelRequest() throws Exception {
        try (BloodgresServer server = BloodgresServer.inMemory("cancel_app");
             BloodgresConnection conn = server.connect()) {
            Thread canceller = new Thread(() -> {
                try {
                    Thread.sleep(30);
                    conn.cancelQuery();
                } catch (Exception ignored) {
                    // Query thread assertion will fail if cancel did not arrive.
                }
            }, "bloodgres-test-cancel");
            canceller.start();

            boolean canceled = false;
            try {
                conn.query("SELECT count(*) FROM generate_series(1, 10000) a, generate_series(1, 10000) b");
                throw new AssertionError("Expected CancelRequest to abort query with 57014");
            } catch (BloodgresException ex) {
                assertEquals("57014", ex.sqlState(), "CancelRequest SQLSTATE");
                canceled = true;
            } finally {
                canceller.join(5_000);
            }
            assertTrue(canceled, "CancelRequest must cancel in-flight query");
            assertEquals("ok", conn.query("SELECT 'ok'").scalar(), "healthy query after cancel");
        }
        pass("testOutOfBandCancelRequest");
    }

    private static void testDurableDirectoryReopen() throws Exception {
        Path tempDir = Files.createTempDirectory("bloodgres-java-durable-");
        try {
            try (BloodgresServer server = BloodgresServer.open(tempDir, "durable_app");
                 BloodgresConnection conn = server.connect()) {
                conn.execute("CREATE TABLE notes (id INT PRIMARY KEY, body TEXT NOT NULL)");
                conn.execute("INSERT INTO notes VALUES (1, 'persisted-across-restart')");
            }
            // Verify clean reopen preserves committed rows.
            try (BloodgresServer reopened = BloodgresServer.open(tempDir, "durable_app");
                 BloodgresConnection conn = reopened.connect()) {
                String body = conn.query("SELECT body FROM notes WHERE id = 1").scalar();
                assertEquals("persisted-across-restart", body, "durable row after reopen");
            }
        } finally {
            deleteRecursive(tempDir);
        }
        pass("testDurableDirectoryReopen");
    }

    private static void testSpringBootSupport() throws Exception {
        try (BloodgresServer server = BloodgresServer.inMemory("spring_app")) {
            Map<String, String> props = BloodgresSpringSupport.springProperties(server);
            assertEquals(server.jdbcUrl(), props.get("spring.datasource.url"), "spring.datasource.url");
            assertEquals("postgres", props.get("spring.datasource.username"), "spring.datasource.username");
            assertEquals(server.jdbcPassword(), props.get("spring.datasource.password"), "spring.datasource.password");
            assertEquals(
                    "org.postgresql.Driver",
                    props.get("spring.datasource.driver-class-name"),
                    "spring.datasource.driver-class-name");

            // Verify @DynamicPropertySource registry::add compatibility (static & instance helpers).
            Map<String, Supplier<Object>> dynamicProps = new LinkedHashMap<>();
            BloodgresSpringSupport.registerDynamicProperties(server, dynamicProps::put);
            assertEquals(4, dynamicProps.size(), "dynamic property count");
            assertEquals(server.jdbcUrl(), dynamicProps.get("spring.datasource.url").get(), "dynamic url");
            assertEquals(server.jdbcPassword(), dynamicProps.get("spring.datasource.password").get(), "dynamic pw");

            Map<String, Supplier<Object>> instanceProps = new LinkedHashMap<>();
            new BloodgresSpringSupport(server).registerDynamicProperties(instanceProps::put);
            assertEquals(4, instanceProps.size(), "instance dynamic property count");
            assertEquals("org.postgresql.Driver", instanceProps.get("spring.datasource.driver-class-name").get(), "driver");

            Map<String, String> flyway = BloodgresSpringSupport.flywayProperties(server);
            assertEquals("true", flyway.get("spring.flyway.enabled"), "flyway enabled");
            assertEquals(server.jdbcUrl(), flyway.get("spring.flyway.url"), "flyway url");
        }
        pass("testSpringBootSupport");
    }

    private static void pass(String name) {
        passed++;
        System.out.println("  [PASS] " + name);
    }

    private static void assertTrue(boolean condition, String message) {
        if (!condition) {
            throw new AssertionError("Assertion failed: " + message);
        }
    }

    private static void assertEquals(Object expected, Object actual, String message) {
        if (expected == null ? actual != null : !expected.equals(actual)) {
            throw new AssertionError(
                    "Assertion failed (" + message + "): expected <" + expected + "> but got <" + actual + ">");
        }
    }

    private static void deleteRecursive(Path root) throws IOException {
        if (!Files.exists(root)) {
            return;
        }
        Files.walkFileTree(root, new SimpleFileVisitor<Path>() {
            @Override
            public FileVisitResult visitFile(Path file, BasicFileAttributes attrs) throws IOException {
                Files.deleteIfExists(file);
                return FileVisitResult.CONTINUE;
            }

            @Override
            public FileVisitResult postVisitDirectory(Path dir, IOException exc) throws IOException {
                Files.deleteIfExists(dir);
                return FileVisitResult.CONTINUE;
            }
        });
    }
}
