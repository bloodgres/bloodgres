# Bloodgres Official Connectors & Polyglot Framework Guide

Bloodgres embeds a full PostgreSQL-dialect engine (MVCC, transactions, savepoints, JSONB, FTS, `pgvector` HNSW, PL/pgSQL, triggers, `statement_timeout`, `CancelRequest`, durable redo WAL) across every major language and backend framework with **zero Docker containers** and **millisecond startup**.

---

## Integration Modes

| Mode | Artifact / Runtime | Cold Boot | Highlights |
|---|---|---:|---|
| **1. Direct In-Process C ABI** | `libbloodgres.a` + `bloodgres.h` | **~0.95 ms** | Zero sockets, sub-millisecond COW `snapshot()`/`branch()`, `dump_image`/`load_image`, `--rt-prefix bloodgres` symbol isolation |
| **2. Freestanding WebAssembly** | `@bloodgres/bloodgres` (npm & JSR) | **~19 ms** | ~602 KiB gz, 0 host imports, Node 18+ / Deno / Browsers / Edge Workers, multi-session MVCC, OPFS persistence |
| **3. PostgreSQL v3.0 Wire Server** | `bloodgres serve` (UDS + TCP) | **~2.0 ms** | Drop-in PostgreSQL v3.0 wire protocol for any existing driver/ORM, 0700 Unix sockets (26–28 µs PK lookup) & authenticated loopback TCP, durable `--dir` WAL |

---

## Official Compatibility Matrix

| Language / Ecosystem | Official Connector | Mode(s) | Supported Drivers & Frameworks | Zero-Dep Wire / Lifecycle |
|---|---|---|---|---|
| **Rust** | [`crates/bloodgres`](../crates/bloodgres) | In-Process C ABI + UDS/TCP Server | Laravel for Rust `0.5.0+`, `tokio-postgres`, `sqlx`, `diesel` | Native Rust crate (`0` Tokio req. for CLI) |
| **C11** | [`connectors/c/`](./c/) | Direct In-Process C ABI | `bloodgres_client.h` single-header, `libpq` (via `serve`) | Pure C11 header (`-std=c11 -Werror`) |
| **C++20** | [`connectors/cpp/`](./cpp/) | Direct In-Process C ABI | `bloodgres.hpp` RAII header (`bloodgres::cpp` CMake), `libpqxx` | Pure C++20 header (`-std=c++20 -Werror`) |
| **Python 3.10+** | [`connectors/python/`](./python/) | PG v3.0 Wire (UDS + TCP) | FastAPI, SQLAlchemy 2, Django, `psycopg 3`, `asyncpg`, `pytest` | Pure stdlib (`bloodgres.server`, `bloodgres.wire`) |
| **Go 1.22+** | [`connectors/go/`](./go/) | PG v3.0 Wire (TCP + UDS) | `pgx/v5`, `pgxpool`, `database/sql`, GORM, `sqlc`, Gin, Echo, Fiber | Pure stdlib `go.mod` (`NewTestServer`, `Connect`) |
| **Java 11+** | [`connectors/java/`](./java/) | PG v3.0 Wire (TCP) | Spring Boot (`@DynamicPropertySource`), Spring Data JPA / Hibernate, Flyway, Liquibase, PostgreSQL JDBC | Pure JDK 11 (`BloodgresServer`, `BloodgresConnection`, `BloodgresSpringSupport`) |
| **Kotlin (JVM)** | [`connectors/kotlin/`](./kotlin/) | PG v3.0 Wire (TCP) | Ktor, JetBrains Exposed, Spring Boot Kotlin, jOOQ, R2DBC, JUnit 5 | Kotlin DSL (`Bloodgres.start { ... }`, `BloodgresJUnit5Extension`) |
| **JavaScript / TypeScript** | [`js/`](../js/) & [`connectors/js-frameworks/`](./js-frameworks/) | Freestanding WASM + PG v3.0 Wire | `@bloodgres/bloodgres` (OPFS/Edge), Prisma, Drizzle ORM, NestJS / TypeORM, Next.js, Hono, Express, `pg` | Pure Node 18+ ESM (`pg_wire_client.mjs`) + zero-import WASM |
| **.NET (C# / F#)** | PG v3.0 Wire (`bloodgres serve`) | PG v3.0 Wire (TCP) | Npgsql, Entity Framework Core, Dapper, ASP.NET Core | Standard `Npgsql` (recipe below) |
| **PHP** | PG v3.0 Wire (`bloodgres serve`) | PG v3.0 Wire (UDS + TCP) | Laravel, Doctrine DBAL, Symfony, `pdo_pgsql` | Standard `pdo_pgsql` (recipe below) |
| **Ruby** | PG v3.0 Wire (`bloodgres serve`) | PG v3.0 Wire (UDS + TCP) | Rails, ActiveRecord, Sequel, `pg` gem | Standard `pg` gem (recipe below) |
| **Elixir** | PG v3.0 Wire (`bloodgres serve`) | PG v3.0 Wire (UDS + TCP) | Phoenix, Ecto, Postgrex | Standard `Postgrex` (recipe below) |

---

## `bloodgres serve` Wire Server Reference

Every wire-based connector manages the standalone `bloodgres` binary:

```bash
# In-memory ephemeral instance (ideal for CI & integration tests)
bloodgres serve --memory --db app --ready-file /tmp/bg-ready.env

# Durable multi-process directory (db.bg + wal.bg, clean checkpoint on SIGTERM/SIGINT)
bloodgres serve --dir ./data/bloodgres --db app --db analytics --ready-file /tmp/bg-ready.env
```

### Atomic `0600` Ready-File Schema

`bloodgres serve --ready-file PATH` writes the connection coordinates atomically with mode `0600` (and mirrors them to stdout):

```env
UDS_URL=postgres://postgres@localhost:43869/app?host=/tmp/bg-12345-a1b2c3d4&sslmode=disable
TCP_URL=postgres://postgres:<32-hex-token>@127.0.0.1:43869/app?sslmode=disable
DATABASE_URL=postgres://postgres@localhost:43869/app?host=/tmp/bg-12345-a1b2c3d4&sslmode=disable
PORT=43869
```

### Security & Protocol Notes

- **Unix Domain Sockets (`UDS_URL`):** Created inside a private `0700` `/tmp/bg-<pid>-<rand>/` directory (`5–20 µs` RTT). Peer connections are trusted by OS user ownership (no password required).
- **Loopback TCP (`TCP_URL`):** Bound strictly to `127.0.0.1:<ephemeral>`. Requires a fresh 128-bit cryptographic hex password via `AuthenticationCleartextPassword`; wrong credentials return SQLSTATE `28P01`.
- **TLS Negotiation:** Loopback TCP accepts PostgreSQL `SSLRequest` (`80877103`) and responds with `'N'`, so clients default cleanly or accept `sslmode=disable`.
- **Graceful Shutdown:** Always stop `bloodgres serve` with `SIGTERM` / `SIGINT` (not `SIGKILL`) so durable `--dir` databases flush a clean atomic checkpoint before exiting.
- **Offline Snapshots & Verification (CLI):** Stop any running `bloodgres serve --dir` owner first (CLI `snapshot` acquires `owner.lock` cleanly and fails if a live server owns `--dir`). For **online/hot** snapshots of a live engine, use the in-process APIs (`Engine::dump_image()` in Rust, `bg_dump_image()` in C11, `db.dump_image()` in C++20, or `db.dumpImage()` in WASM):
  ```bash
  bloodgres snapshot --dir ./data/bloodgres --out backup.bgimg
  bloodgres verify backup.bgimg
  bloodgres restore --in backup.bgimg --dir ./data/restored
  ```

### Bloodgres v0.5.0 Compatibility & Current Limits

Keep these v0.5.0 scope boundaries in mind when pairing third-party ORMs and migration tools with `bloodgres serve`:

- **Schema:** Single `public` schema (multi-schema `CREATE SCHEMA` / custom `search_path` lands in Phase 14; targeting non-`public` schemas returns SQLSTATE `0A000`).
- **System Catalogs & `pg_dump`:** Implements 60+ `pg_catalog` and `information_schema` views (`pg_class`, `pg_attribute`, `pg_index`, `pg_constraint`, `pg_depend`, `pg_sequence`/`pg_sequences`, `pg_indexes`, `pg_description`, `pg_settings`, `pg_roles`/`pg_authid`, `pg_policies`, `pg_inherits`/`pg_partitioned_table`, `pg_stat_*`, `pg_statio_*`, `pg_replication_slots`, `pg_stat_replication`, etc.) with live PostgreSQL 16 `pg_dump` / `pg_restore` parity. Explicit SQL migrations (`prisma migrate deploy`, Drizzle SQL migrations, Flyway, or raw DDL) remain the fastest deterministic path.
- **Shipped Through v0.5.0 (Phases 0–13):** `COPY ... FROM/TO STDIN/STDOUT`, `LISTEN`/`NOTIFY`, `MERGE`, `MATERIALIZED VIEW`, `REPEATABLE READ` & `SERIALIZABLE` (SSI), roles & `GRANT`/`REVOKE`, Row-Level Security (`CREATE POLICY`), declarative partitioning, `SCRAM-SHA-256` / `SCRAM-SHA-256-PLUS` & TLS 1.3 (`--tls-cert`/`--tls-key`/`--require-tls`), out-of-core slotted pages/TOAST/spilling, WAL archiving & PITR, and physical/logical streaming replication. Remaining PostgreSQL features (multi-schema, composite types/domains, window frame clauses, FDW, two-phase commit) are tracked in Phases 14–18 (`v1.0`).

---

## Quick Examples by Language

### Java 11+ & Spring Boot ([`connectors/java/`](./java/))

```java
try (BloodgresServer bg = BloodgresServer.inMemory("app");
     BloodgresConnection conn = bg.connect()) {
    conn.execute("CREATE TABLE items (id BIGSERIAL PRIMARY KEY, name TEXT)");
    conn.execute("INSERT INTO items (name) VALUES ('bloodgres')");
    System.out.println(conn.query("SELECT name FROM items").scalar());
}
```

Spring Boot `@DynamicPropertySource` (zero Testcontainers, works with Spring Data JPA / Hibernate / Flyway):

```java
@DynamicPropertySource
static void bloodgresProperties(DynamicPropertyRegistry registry) {
    BloodgresSpringSupport.registerDynamicProperties(BLOODGRES, registry::add);
}
```

### Kotlin — Ktor, Exposed, Spring Boot, jOOQ ([`connectors/kotlin/`](./kotlin/))

```kotlin
Bloodgres.start {
    inMemory()
    database("app")
}.use { bg ->
    val props = bg.springProperties() // spring.datasource.{url,username,password,driver-class-name}
    val r2dbc = bg.r2dbcUrl           // r2dbc:postgresql://127.0.0.1:<port>/app?sslMode=disable
}
```

### Go 1.22+ — `pgx/v5`, `database/sql`, GORM, `sqlc`, Gin ([`connectors/go/`](./go/))

```go
func TestOrdersAPI(t *testing.T) {
    bg := bloodgres.NewTestServer(t, bloodgres.Options{Database: "orders"})
    pool, err := pgxpool.New(context.Background(), bg.PgxDSN())
    if err != nil {
        t.Fatal(err)
    }
    defer pool.Close()
}
```

### Python 3.10+ — FastAPI, SQLAlchemy 2, Django, `pytest` ([`connectors/python/`](./python/))

```python
from bloodgres import Bloodgres

with Bloodgres.in_memory(db="app") as bg:
    # Works with SQLAlchemy 2 (bg.sqlalchemy_url("psycopg")), Django (bg.django_db_config()),
    # asyncpg, psycopg 3, or built-in zero-dep bg.connect():
    with bg.connect() as conn:
        conn.execute("CREATE TABLE notes (id BIGSERIAL PRIMARY KEY, body TEXT)")
```

### JavaScript / TypeScript ([`js/`](../js/) & [`connectors/js-frameworks/`](./js-frameworks/))

See [`connectors/js-frameworks/README.md`](./js-frameworks/README.md) for complete Prisma, Drizzle ORM, NestJS / TypeORM, Next.js, Hono, and Express recipes.

### C11 & C++20 In-Process ([`connectors/c/`](./c/) & [`connectors/cpp/`](./cpp/))

```cpp
#include "bloodgres.hpp"

auto db = bloodgres::Database::in_memory();
db.exec("CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT)");
auto snap = db.snapshot();
auto branch = db.branch(snap); // sub-millisecond isolated copy
```

---

## Polyglot Recipes (.NET, PHP, Ruby, Elixir)

Because `bloodgres serve` speaks standard PostgreSQL v3.0 wire protocol, any mature PostgreSQL driver connects directly out of the box.

### .NET (C# — Npgsql & Entity Framework Core)

Start `bloodgres serve --dir ./.bloodgres/dotnet --db app --ready-file ready.env` and pass the parsed loopback TCP host, port, password, and database to `NpgsqlConnectionStringBuilder` (with `SslMode=Disable`):

```csharp
using Microsoft.EntityFrameworkCore;
using Npgsql;

var tcpUri = new Uri(Environment.GetEnvironmentVariable("BLOODGRES_TCP_URL")!);
var userInfo = tcpUri.UserInfo.Split(':', 2);

var connString = new NpgsqlConnectionStringBuilder
{
    Host = tcpUri.Host,
    Port = tcpUri.Port,
    Username = Uri.UnescapeDataString(userInfo[0]),
    Password = Uri.UnescapeDataString(userInfo[1]),
    Database = Uri.UnescapeDataString(tcpUri.AbsolutePath.TrimStart('/')),
    SslMode = SslMode.Disable,
    Pooling = true,
}.ConnectionString;

// Direct Npgsql / Dapper:
await using var dataSource = NpgsqlDataSource.Create(connString);
await using var cmd = dataSource.CreateCommand("SELECT current_database(), 1 + 1");
await using var reader = await cmd.ExecuteReaderAsync();
while (await reader.ReadAsync())
    Console.WriteLine($"{reader.GetString(0)} => {reader.GetInt32(1)}");

// Entity Framework Core (Program.cs):
// builder.Services.AddDbContext<AppDbContext>(opt => opt.UseNpgsql(connString));
```

### PHP (Laravel & `pdo_pgsql`)

Start `bloodgres serve --dir storage/bloodgres --db laravel --ready-file storage/bloodgres.env`, then connect via `pdo_pgsql` or Laravel's PostgreSQL driver:

```php
<?php
// Direct PDO (`pdo_pgsql`) using TCP_URL with proper percent-decoding and DSN quoting:
$url = parse_url(getenv('BLOODGRES_TCP_URL'));
$quotePdo = static fn(string $v): string => "'" . str_replace(["\\", "'"], ["\\\\", "\\'"], $v) . "'";
$dsn = sprintf(
    'pgsql:host=%s;port=%d;dbname=%s;sslmode=disable',
    $quotePdo(rawurldecode($url['host'] ?? '127.0.0.1')),
    (int) ($url['port'] ?? 5432),
    $quotePdo(rawurldecode(ltrim($url['path'] ?? '/postgres', '/')))
);

$pdo = new PDO(
    $dsn,
    rawurldecode($url['user'] ?? 'postgres'),
    rawurldecode($url['pass'] ?? ''),
    [PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION]
);
$pdo->exec('CREATE TABLE IF NOT EXISTS posts (id BIGSERIAL PRIMARY KEY, title TEXT NOT NULL)');
$pdo->exec("INSERT INTO posts (title) VALUES ('Hello from PHP + Bloodgres')");
var_dump($pdo->query('SELECT * FROM posts')->fetchAll(PDO::FETCH_ASSOC));
```

For **Laravel** (`.env` / `config/database.php`):

```env
DB_CONNECTION=pgsql
DATABASE_URL=postgres://postgres:<token>@127.0.0.1:<port>/laravel?sslmode=disable
```

### Ruby (Rails / ActiveRecord & `pg` gem)

Start `bloodgres serve --dir tmp/bloodgres --db app_dev --ready-file tmp/bloodgres.env`:

```ruby
require "pg"

# Direct `pg` gem (works with both TCP_URL and UDS_URL):
conn = PG.connect(ENV.fetch("BLOODGRES_TCP_URL"))
conn.exec("CREATE TABLE IF NOT EXISTS users (id BIGSERIAL PRIMARY KEY, name TEXT NOT NULL)")
conn.exec_params("INSERT INTO users (name) VALUES ($1) RETURNING id, name", ["Matz"]) do |res|
  puts res[0].inspect
end
conn.close
```

For **Rails / ActiveRecord** (`config/database.yml`):

```yaml
development:
  adapter: postgresql
  url: <%= ENV.fetch("DATABASE_URL") %> # Accepts Bloodgres UDS_URL or TCP_URL directly
  pool: <%= ENV.fetch("RAILS_MAX_THREADS", 5) %>

test:
  adapter: postgresql
  url: <%= ENV.fetch("TEST_BLOODGRES_URL") %>
```

### Elixir (Phoenix / Ecto & Postgrex)

Start `bloodgres serve --dir _build/bloodgres --db phoenix_dev --ready-file _build/bloodgres.env`:

```elixir
# config/dev.exs (or config/test.exs)
config :my_app, MyApp.Repo,
  url: System.fetch_env!("BLOODGRES_TCP_URL"),
  ssl: false,
  pool_size: 10
```

Or connect directly with `Postgrex` (including native `pgvector` HNSW queries):

```elixir
uri = URI.parse(System.fetch_env!("BLOODGRES_TCP_URL"))
[raw_user, raw_password] = String.split(uri.userinfo || "postgres:", ":", parts: 2)

{:ok, pid} =
  Postgrex.start_link(
    hostname: uri.host,
    port: uri.port,
    username: URI.decode(raw_user),
    password: URI.decode(raw_password),
    database: uri.path |> String.trim_leading("/") |> URI.decode(),
    ssl: false
  )

{:ok, _} = Postgrex.query(pid, "CREATE EXTENSION IF NOT EXISTS vector", [])
{:ok, res} = Postgrex.query(pid, "SELECT 1 + 1 AS sum", [])
IO.inspect(res.rows) # [[2]]
```
