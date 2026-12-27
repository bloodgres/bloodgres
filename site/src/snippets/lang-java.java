// Plain JDK 11: start a server, run SQL, stop it.
try (BloodgresServer bg = BloodgresServer.inMemory("app");
     BloodgresConnection conn = bg.connect()) {
    conn.execute("CREATE TABLE items (id BIGSERIAL PRIMARY KEY, name TEXT)");
    conn.execute("INSERT INTO items (name) VALUES ('bloodgres')");
    System.out.println(conn.query("SELECT name FROM items").scalar());
}

// Spring Boot tests: no Testcontainers. Works with Spring Data JPA, Hibernate and Flyway.
@DynamicPropertySource
static void bloodgresProperties(DynamicPropertyRegistry registry) {
    BloodgresSpringSupport.registerDynamicProperties(BLOODGRES, registry::add);
}
