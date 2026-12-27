// Plain JDK 11: start a server, run SQL, stop it.
try (BloodgresServer bg = BloodgresServer.inMemory("app");
     BloodgresConnection conn = bg.connect()) {
    conn.execute("CREATE TABLE items (id BIGSERIAL PRIMARY KEY, name TEXT)");
    conn.execute("INSERT INTO items (name) VALUES ('bloodgres')");
    System.out.println(conn.query("SELECT name FROM items").scalar());
}

// Spring Boot tests: no Testcontainers. With Spring Data JPA,
// set spring.jpa.hibernate.ddl-auto=none and create the tables with SQL.
@DynamicPropertySource
static void bloodgresProperties(DynamicPropertyRegistry registry) {
    BloodgresSpringSupport.registerDynamicProperties(BLOODGRES, registry::add);
}
