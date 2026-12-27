import dev.bloodgres.Bloodgres

Bloodgres.start {
    inMemory()
    database("app")
}.use { bg ->
    // Ktor + Exposed + HikariCP: a normal JDBC data source.
    val dataSource = HikariDataSource(HikariConfig().apply {
        jdbcUrl = bg.jdbcUrl
        username = bg.username
        password = bg.password
    })
    Database.connect(dataSource)

    val props = bg.springProperties() // spring.datasource.{url,username,password,driver-class-name}
    val r2dbc = bg.r2dbcUrl           // r2dbc:postgresql://127.0.0.1:<port>/app?sslMode=disable
}
