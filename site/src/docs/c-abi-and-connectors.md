---
title: C ABI, packaging and language connectors
description: The 25 functions of Bloodgres C ABI version 1, build and platform rules, the C, C++, Python, Go, Java, Kotlin and JavaScript connectors, recipes for other languages, and tested driver and ORM compatibility.
canonical_url: https://bloodgres.github.io/bloodgres/docs/c-abi-and-connectors.md
order: 13
applies_to: C ABI version 1, engine and connectors 0.6.2 (Phases 0-18)
scope: Status codes, ownership and threading rules, function signatures, trap handling, library lookup, platforms, connector APIs, driver settings that are needed, drivers that fail
related: [rust-api-and-cli.md](rust-api-and-cli.md), [wasm-js-and-opfs.md](wasm-js-and-opfs.md), [wire-protocol-and-troubleshooting.md](wire-protocol-and-troubleshooting.md), [security-auth-and-rls.md](security-auth-and-rls.md)
sources: blood/pkg/bloodgres_cabi/src/abi.blood, crates/bloodgres-sys/src/lib.rs, crates/bloodgres-sys/build.rs, docs/PACKAGING.md, connectors/README.md, connectors/c/bloodgres_client.h, connectors/cpp/bloodgres.hpp, connectors/python/bloodgres, connectors/go/bloodgres.go, connectors/java/src, connectors/kotlin/src, connectors/js-frameworks/pg_wire_client.mjs, scripts/test-connectors.sh
---

# C ABI, packaging and language connectors

## Choose how to connect {#choose}

| Your program | Use |
| --- | --- |
| C or C++, in process | [C header](#c-connector) or [C++ header](#cpp-connector) over the C ABI |
| Rust | [The crate](rust-api-and-cli.md) |
| Browser, or JavaScript in process | [WASM package](wasm-js-and-opfs.md) |
| Any other language | `bloodgres serve` and a PostgreSQL driver. A connector starts and stops the process for you |
| An ORM | Read [driver compatibility](#drivers) **first** |

## Driver and ORM compatibility {#drivers}

Tested with real drivers against Bloodgres (`0.5.0`–`0.6.2`). Remaining failures come from functions, settings and catalogs that Bloodgres does not implement ([list](system-catalogs-and-gucs.md#missing-relations)).

| Driver or ORM | Result | What to do |
| --- | --- | --- |
| `tokio-postgres` | Works | |
| `sqlx` 0.8 | Works, also arrays, ranges and its migrations | `vector` needs `CREATE EXTENSION vector` first. Enum columns fail (`22P02`): cast to `text` in SQL |
| `psycopg2` | Works | |
| `psycopg` 3 | Works | Named (server-side) cursors fail: `DECLARE` is `0A000` |
| `asyncpg` | Works, also arrays, ranges, enums and `jsonb` | `vector` needs `CREATE EXTENSION vector` first |
| SQLAlchemy 2 with `psycopg` | Fails at connect by default (`to_regtype`) | `create_engine(url, use_native_hstore=False)` |
| SQLAlchemy 2 with `psycopg2` or `asyncpg` | Works | |
| SQLAlchemy `create_all()`, `drop_all()` | Works, also when repeated | |
| SQLAlchemy `inspect()` | Names of tables, views, schemas and enums, foreign keys, checks and comments work. Columns, primary keys and indexes fail | |
| SQLAlchemy `reflect()`, Alembic autogenerate | Fails (`pg_collation_is_visible`, `unnest(int2vector)`) | Write migrations by hand |
| Django 6: `migrate`, models, `atomic()`, `JSONField` | Works | |
| Django `inspectdb` | Runs, but cannot read the tables | Write the models by hand |
| Django `.iterator()` | Fails (`pg_cursors`) | Set `DISABLE_SERVER_SIDE_CURSORS` to `True` |
| Node `pg` 8 | Works | |
| Drizzle with `pg` | Queries and transactions work | Create tables with SQL |
| Knex 3 | Works, with schema builder, `hasTable`, `columnInfo` and migrations | |
| `postgres` 3 (postgres.js) | Works with its defaults, also cursors and transactions | |
| TypeORM 1.1 | **Cannot connect** (`SELECT * FROM current_schema()`) | None; use another library |
| Prisma Client 6 | Works: create, find, upsert, `$transaction`, raw SQL | Create tables with SQL |
| Prisma 6 `migrate deploy`, `db push`, `db pull` | **Fails** (`server_version_num`) | None |
| PostgreSQL JDBC 42.7 | Queries, batches, arrays, generated keys and `setFetchSize` work | |
| JDBC `DatabaseMetaData` | `getTables`, `getColumns`, `getFunctions`, `getCatalogs` work. `getPrimaryKeys`, `getIndexInfo`, `getImportedKeys`, `getSchemas`, `getTypeInfo` fail | DO NOT use Hibernate `ddl-auto=update` or `validate` |
| `psql` 16 / 18 | SQL and most listing commands work | [Which commands](#psql) |
| `pg_dump`, `pg_restore` 16 / 18 | Work (verified live against PostgreSQL 18.7) | [Options and limits](storage-durability-and-pitr.md#pg-dump) |
| pgx, Npgsql, `pdo_pgsql`, `pg` gem, Postgrex | Not tested here | Recipes: [other languages](#other-languages) |

For every driver:

- Turn TLS off with `sslmode=disable`, unless the server has TLS.
- Prefer `text` casts for values of type `vector` when the driver has no codec for OID 16385.
- Read-only transactions work: a write in one fails with `25006`. That covers `SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY` too, which drivers send for read-only connections.

### psql commands {#psql}

| Result | Commands of `psql` 16 / 18 |
| --- | --- |
| Work | `\d` without a name, `\dt`, `\di`, `\ds`, `\dv`, `\dm`, `\dP`, `\df`, `\dn`, `\du`, `\dg`, `\l`, `\dT`, `\dx`, `\dp`, `\ddp`, `\dy`, `\dA`, `\drds`; `\d name` for a view, a sequence or an index |
| Work, but always empty | `\dC`, `\da`, `\dL`, `\dconfig` |
| Fail | **`\d table`**, `\d+ table`, `\dt+`, `\dd`, `\sf`, `\sv`, `\dO`, `\db`, `\do`, `\dF` |

To see one table, read its columns, or print its definition from the shell:

```sh
pg_dump --schema-only --table=person "$DATABASE_URL"
```

## C ABI version 1 {#c-abi}

Header: `blood/target/include/bloodgres.h`. Library: `libbloodgres.a`. `bloodgres_abi_version()` returns `1`.

### Status codes {#status-codes}

| Name | Value | Meaning |
| --- | --- | --- |
| `BLOODGRES_TRAP` | 0 | The engine crashed inside this call. It is poisoned; read the trap record |
| `BLOODGRES_OK` | 1 | Success |
| `BLOODGRES_NEED_MORE` | 2 | `session_feed`: the message is incomplete |
| `BLOODGRES_BUF_SMALL` | 3 | The output needs `*needed` bytes |
| `BLOODGRES_WOULD_BLOCK` | 4 | `session_feed`: the statement waits for a lock |
| `BLOODGRES_TERMINATED` | 5 | `session_feed`: the session ended |
| `BLOODGRES_ERR_INVALID` | -1 | Bad argument, damaged data, or a file error |
| `BLOODGRES_ERR_NOT_FOUND` | -2 | Unknown handle or snapshot. Under heavy parallel use an engine call can return it for a short time; the Rust crate tries up to 16 times |

DO NOT test the result for zero to find success: `0` is a crash and `1` is success. The one exception is `bloodgres_thread_enter`, where `0` is success.

### Engine functions {#engine-functions}

```c
uint32_t bloodgres_abi_version(void);
int32_t  bloodgres_engine_open(const uint8_t *path, size_t path_len, uint64_t *out_engine);
int32_t  bloodgres_engine_close(uint64_t engine);
int32_t  bloodgres_engine_checkpoint(uint64_t engine);
int32_t  bloodgres_engine_snapshot(uint64_t engine, uint64_t *out_snap);
int32_t  bloodgres_engine_branch(uint64_t engine, uint64_t snap_id, uint64_t *out_engine);
uint64_t bloodgres_engine_wal_bytes(uint64_t engine);
int32_t  bloodgres_engine_dump_image(uint64_t engine, uint8_t *out, size_t out_len, uint64_t *needed);
int32_t  bloodgres_engine_load_image(const uint8_t *image, size_t image_len, uint64_t *out_engine);
int32_t  bloodgres_engine_cancel_query(uint64_t engine, int32_t pid, int32_t secret_key);
int32_t  bloodgres_engine_cancel_all(uint64_t engine);
int32_t  bloodgres_engine_set_archive_dir(uint64_t engine, const uint8_t *path, size_t path_len);
int32_t  bloodgres_engine_set_standby(uint64_t engine, int32_t on);
int32_t  bloodgres_engine_wal_read_since(uint64_t engine, uint64_t from_lsn, uint8_t *out, size_t out_len, uint64_t *needed);
int32_t  bloodgres_engine_apply_wal(uint64_t engine, const uint8_t *data, size_t data_len, uint64_t *out_lsn);
int32_t  bloodgres_engine_restore_pitr(const uint8_t *image, size_t image_len,
                                       const uint8_t *archive, size_t archive_len,
                                       const uint8_t *target_dir, size_t target_dir_len,
                                       int32_t target_kind, int64_t target_val,
                                       int32_t inclusive, uint64_t *out_lsn);
```

| Function | Rules |
| --- | --- |
| `engine_open` | An empty path or `:memory:` is in memory. Paths are UTF-8 and not NUL-terminated. **Takes no lock** |
| `engine_close` | Checkpoints. Snapshots end. Open sessions stay valid: close each of them too, best before the engine |
| `engine_checkpoint` | `-1` when files cannot be written, or a transaction is changing the schema |
| `engine_snapshot`, `engine_branch` | The branch is a new in-memory engine; close it too |
| `engine_dump_image`, `engine_wal_read_since` | Call with a small buffer, read `*needed`, call again. The state may have grown in between: repeat while the result is `3` |
| `engine_cancel_query` | `-2` when no session has this pid and key |
| `engine_set_archive_dir` | An empty path turns archiving off |
| `engine_set_standby` | `1` = read-only standby, `0` = promote |
| `engine_apply_wal` | Only on a standby. A gap or damage is `-1` |
| `engine_restore_pitr` | `target_kind`: `0` latest, `1` transaction ID, `2` microseconds since 2000-01-01 UTC |

### Session functions {#session-functions}

```c
int32_t bloodgres_session_open(uint64_t engine, uint64_t *out_session);
int32_t bloodgres_session_feed(uint64_t session, const uint8_t *in, size_t in_len,
                               uint8_t *out, size_t out_len, uint64_t *needed);
int32_t bloodgres_session_close(uint64_t session);
```

- `session_feed` speaks the [PostgreSQL protocol](wire-protocol-and-troubleshooting.md). Send a startup message first; no password is asked.
- On `1`, the first `*needed` bytes of `out` are the reply. On `5`, they are the last reply, such as an error message; it may be empty.
- On `3`, the input **was used**. Call again with `in_len = 0` and a buffer of at least `*needed` bytes. DO NOT send the input again: the statement would run twice.
- On `4`, call again later with `in_len = 0`.
- Use one session from one thread at a time. Different sessions may run in different threads.

### Runtime functions {#runtime-functions}

```c
int32_t     bloodgres_thread_enter(void);
void        bloodgres_thread_leave(void);
int32_t     bloodgres_last_trap_code(void);
const char *bloodgres_last_trap_msg(void);
int32_t     bloodgres_cdylib_last_trap(void);
int32_t     bloodgres_test_trap(int32_t trigger);
```

| Function | Rules |
| --- | --- |
| `thread_enter` | Call once in each thread before other functions. **Returns `0` on success** |
| `thread_leave` | Call before the thread ends |
| `last_trap_code`, `last_trap_msg` | The last trap of **this thread**. Copy the text at once |
| `cdylib_last_trap` | Trap state of the library |
| `test_trap` | Traps on purpose when `trigger` is not `0`, for tests |

### Memory and trap rules {#abi-rules}

- Memory behind a `const` pointer must not change during the call.
- Memory behind a writable pointer must not be used by anyone else during the call. An overlap with another argument is a trap.
- After a result of `0`, the engine does not work any more. DO NOT call `engine_close` on it: a checkpoint could replace good files. Leave the handle and open the directory again; the WAL is replayed. The host process keeps running.
- All global symbols start with `bloodgres_`. The library is built with `--rt-prefix bloodgres`, so it can be linked beside another program written in Blood.

## Packaging {#packaging}

Version `0.6.2` is on GitHub Releases and the Go module proxy only. The manifests in the repository say `0.6.2` for every package, but the other registries still serve `0.5.0`:

| Registry | Newest version | Install |
| --- | --- | --- |
| GitHub Releases | **`0.6.2`** | Libraries for [these targets](#platforms), the `bloodgres` command for Linux (x86-64 and arm64, glibc), `bloodgres.oz.wasm`, `SHA256SUMS.txt` |
| Go proxy | **`0.6.2`** | `go get github.com/bloodgres/bloodgres/connectors/go@v0.6.2` |
| crates.io | `0.5.0`: `bloodgres`, `bloodgres-sys`, 5 `bloodgres-lib-<target>` | `cargo add bloodgres` gives `0.5.0`; `bloodgres = "0.6.2"` does not resolve |
| npm, JSR | `0.5.0`: `@bloodgres/bloodgres` | `npm install @bloodgres/bloodgres`, `deno add jsr:@bloodgres/bloodgres` give `0.5.0` |
| PyPI | `0.5.0`: `bloodgres` | `pip install bloodgres` gives `0.5.0`. The connector starts whatever `bloodgres` command it finds, so it also runs a `0.6.2` server |
| Maven Central | None | Install `connectors/java` in your local repository |

To use `0.6.2` from Rust without a Blood compiler, take the crate from the Git tag and the library from the release:

```sh
curl -LO https://github.com/bloodgres/bloodgres/releases/download/v0.6.2/bloodgres-lib-x86_64-unknown-linux-gnu-0.6.2.tar.gz
tar -xzf bloodgres-lib-x86_64-unknown-linux-gnu-0.6.2.tar.gz
export BLOODGRES_PREBUILT_DIR="$PWD/bloodgres-lib-x86_64-unknown-linux-gnu"
cargo add bloodgres --git https://github.com/bloodgres/bloodgres --tag v0.6.2
```

### How the Rust build finds the library {#library-lookup}

| Order | Source | Notes |
| --- | --- | --- |
| 1 | `DOCS_RS` is set | Links nothing; for building the documentation |
| 2 | `BLOODGRES_LIB_DIR` | Absolute path. Missing library: error, no further search |
| 3 | `BLOODGRES_PREBUILT_DIR` | Unpacked prebuilt release package. Missing library: error |
| 4 | `blood/target` in the repository | After `scripts/build-native.sh` (only inside a git checkout) |
| 5 | Feature `from-source` | Needs Blood `0.0.23` and Clang 16; Linux and Apple arm64; only for git and path dependencies |
| 6 | `bloodgres-lib-<target>` crate | Only when `bloodgres-sys` depends on it. Version `0.5.0` on crates.io does so for 3 targets: `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin`. In the `0.6.2` source those dependencies are commented out |

```sh
./scripts/build-native.sh                       # writes blood/target/libbloodgres.a and include/bloodgres.h
export BLOODGRES_LIB_DIR="$PWD/blood/target"
cargo build --release -p bloodgres --bin bloodgres
```

### Platforms {#platforms}

| Target | Library | State |
| --- | --- | --- |
| `x86_64-unknown-linux-gnu` | Static | Verified; in the `0.6.2` release. CPU with x86-64-v3; glibc as below |
| `aarch64-unknown-linux-gnu` | Static | Built in release CI; in the `0.6.2` release. Armv8.2 with dot product; glibc as below |
| `x86_64-unknown-linux-musl` | Static | Verified on Alpine; in the `0.6.2` release (experimental) |
| `aarch64-unknown-linux-musl` | Static | Built in release CI; in the `0.6.2` release (experimental) |
| `aarch64-apple-darwin` | Static | Verified in CI. **Not in the `0.6.2` release**: build from source, or use `0.5.0` from crates.io. macOS 15; set `MACOSX_DEPLOYMENT_TARGET=15.0` |
| `x86_64-apple-darwin` | Dynamic | Experimental; not in the `0.6.2` release |
| `x86_64-pc-windows-msvc` | Dynamic | Built in release CI; in the `0.6.2` release (experimental) |
| `wasm32` | `bloodgres.oz.wasm` | Verified; in the `0.6.2` release; `0.5.0` on npm and JSR; see [WASM](wasm-js-and-opfs.md) |

On Linux, link `pthread`, `dl` and `m`. An older x86-64 CPU stops with an illegal instruction.

glibc: the static library works with 2.27 or later when you link your program on that system. The `bloodgres` command of the `0.6.2` release was linked on a newer one and needs **glibc 2.34 or later** (Debian 12, Ubuntu 22.04, RHEL 9). On an older system, build the command there.

## C11 connector {#c-connector}

One header: `connectors/c/bloodgres_client.h`. All functions are `static inline`. In a program with several source files, define `BLOODGRES_CLIENT_EXTERN` in all of them, and `BLOODGRES_CLIENT_IMPLEMENTATION` in exactly one.

```c Template: main.c
#include "bloodgres_client.h"
#include <stdio.h>

int main(void) {
    bg_db_t *db = bg_open_memory();
    if (!db) return 1;
    bg_exec(db, "CREATE TABLE t (id INT PRIMARY KEY, name TEXT)");
    bg_exec(db, "INSERT INTO t VALUES (1, 'Ada')");

    bg_result_t *res = bg_query(db, "SELECT id, name FROM t");
    if (!bg_result_ok(res)) {
        fprintf(stderr, "%s: %s\n", bg_result_sqlstate(res), bg_result_error(res));
    } else {
        for (size_t row = 0; row < bg_result_nrows(res); row++)
            printf("%s %s\n", bg_result_value(res, row, 0), bg_result_value(res, row, 1));
    }
    bg_result_free(res);
    bg_close(db);
    return 0;
}
```

```sh
cc -std=c11 -Iconnectors/c -Iblood/target/include main.c blood/target/libbloodgres.a -lpthread -ldl -lm -o main
```

| Group | Functions |
| --- | --- |
| Open | `bg_open_memory()`, `bg_open(path)`, `bg_open_ex(path, user, database)`, `bg_open_session(parent, user, database)`, `bg_close(db)` |
| Run | `bg_query(db, sql)` → `bg_result_t *`, `bg_exec(db, sql)` → `bg_status_t` |
| Result | `bg_result_ok(res)`, `bg_result_status(res)`, `bg_result_sqlstate(res)`, `bg_result_error(res)`, `bg_result_command_tag(res)`, `bg_result_ncols(res)`, `bg_result_nrows(res)`, `bg_result_col_name(res, col)`, `bg_result_col_oid(res, col)`, `bg_result_is_null(res, row, col)`, `bg_result_value(res, row, col)`, `bg_result_value_len(res, row, col)`, `bg_result_free(res)` |
| Branch and image | `bg_snapshot(db, &snap)`, `bg_branch(db, snap)`, `bg_branch_ex(db, snap, user, database)`, `bg_dump_image(db, &buf, &len)`, `bg_free_image(buf)`, `bg_load_image(data, len)`, `bg_load_image_ex(data, len, user, database)` |
| Control | `bg_checkpoint`, `bg_wal_bytes`, `bg_cancel_query(db, pid, secret)`, `bg_backend_pid`, `bg_backend_secret`, `bg_is_poisoned`, `bg_last_sqlstate`, `bg_last_error`, `bg_abi_version` |
| Threads | `bg_thread_retain()`, `bg_thread_release()` |

| `bg_status_t` | Value |
| --- | --- |
| `BG_OK` | 0 |
| `BG_ERR_SQL` | 1 |
| `BG_ERR_ABI` | 2 |
| `BG_ERR_TRAP` | 3 |
| `BG_ERR_NOMEM` | 4 |
| `BG_ERR_PROTOCOL` | 5 |
| `BG_ERR_INVALID` | 6 |
| `BG_ERR_NOT_FOUND` | 7 |
| `BG_ERR_POISONED` | 8 |
| `BG_ERR_THREAD` | 9 |

- Values are text. There are no bound parameters. DO NOT put user input into the SQL text. For input, send Parse and Bind messages through [`bloodgres_session_feed`](#session-functions), or run `bloodgres serve` and use a driver with parameters, such as libpq.
- `bg_open` returns `NULL` on failure and gives no reason.
- `bg_open` takes no directory lock. DO NOT open a directory that another process uses.
- There is no wrapper for archive, standby, WAL and PITR; call the C ABI.

## C++20 connector {#cpp-connector}

One header: `connectors/cpp/bloodgres.hpp`. CMake target: `bloodgres::cpp`.

```cpp Template: main.cpp
#include "bloodgres.hpp"
#include <iostream>
#include <optional>

int main() {
    try {
        auto db = bloodgres::Database::in_memory();
        db.exec("CREATE TABLE t (id INT PRIMARY KEY, name TEXT)");
        db.exec("INSERT INTO t VALUES (1, 'Ada'), (2, NULL)");
        for (const auto& row : db.query("SELECT id, name FROM t ORDER BY id"))
            std::cout << row.get<int>("id") << ' '
                      << row.get<std::optional<std::string>>("name").value_or("none") << '\n';
    } catch (const bloodgres::Error& e) {
        std::cerr << e.sqlstate() << ": " << e.what() << '\n';
        return 1;
    }
}
```

| Class | Members |
| --- | --- |
| `Database` | Static `in_memory(user, db)`, `open(path, user, db)`, `from_image(bytes, user, db)`, `abi_version()`; `query`, `exec`, `open_session`, `default_session`, `snapshot`, `branch`, `dump_image`, `checkpoint`, `cancel_query`, `wal_bytes`, `backend_pid`, `backend_secret`, `is_poisoned` |
| `Session` | `query`, `exec`, `backend_pid`, `backend_secret`, `tx_status` |
| `Transaction` | `commit`, `rollback`; rolls back in the destructor when not committed |
| `Result` | `columns`, `rows`, `size`, `empty`, `[]`, `begin`, `end`, `command_tag`, `affected_rows`, `tx_status` |
| `Row` | `size`, `empty`, `is_null`, `[]`, `at`, `get<T>(index or name)`; `T` is `std::string`, `std::string_view`, `bool`, an integer, a float or `std::optional` of these |
| `Error` | `message`, `sqlstate`, `severity`, `routine`, `abi_code`, `is_trap` |
| `Snapshot` | `id` |

There are no bound parameters here either: DO NOT put user input into the SQL text (see the C connector).

SQLSTATE codes made by the header itself: `08006` open failed, `08003` object was moved from, `22004` `NULL` read into a type that is not optional, `22P02` value or image cannot be parsed, `22023` bad argument, `54000` too large.

## Connectors that start the server {#wire-connectors}

The Python, Go, Java, Kotlin and JavaScript connectors run `bloodgres serve` as a child process and read its ready file.

| Rule | Value |
| --- | --- |
| How the program is found | Explicit path, then `BLOODGRES_BIN`, then `PATH`, then `target/release` and `target/debug` near the working directory |
| Built-in client | For tests and scripts: text values, no parameters, no TLS, no SCRAM. For applications, give the URL to a real driver |
| Data directory | The child takes the [lock](rust-api-and-cli.md#shared). A second start on the directory fails |
| End | Closing stops the child with a checkpoint |
| Examples below | The Python, Java and Go programs were run. The Kotlin and TypeScript ones follow the source and were not compiled |

### Python {#python}

Python 3.10 or later; package `bloodgres` on PyPI (`pip install bloodgres` gives `0.5.0`; source of `0.6.2` in `connectors/python`); standard library only.

```python
from bloodgres import Bloodgres, BloodgresError

with Bloodgres.in_memory(db="app") as bg:
    with bg.connect() as conn:
        conn.execute("CREATE TABLE items (id BIGSERIAL PRIMARY KEY, name TEXT UNIQUE)")
        conn.execute("INSERT INTO items (name) VALUES ('espresso')")
        print(conn.query("SELECT id, name FROM items").dicts())
        try:
            conn.execute("INSERT INTO items (name) VALUES ('espresso')")
        except BloodgresError as e:
            print(e.sqlstate)  # 23505
```

| Item | Members |
| --- | --- |
| Start | `Bloodgres.in_memory(db="app", *, dbs, bin_path, startup_timeout=10)`, `Bloodgres.open(data_dir, db="app", …)`, `start()`, `await astart()`, `close(timeout=10)`; `with` and `async with` |
| Properties | `database_url`, `tcp_url`, `uds_url`, `port`, `password`, `socket_dir`, `db`, `data_dir`, `pid`, `is_running` |
| URLs | `url(db, transport)`, `sqlalchemy_url(driver="psycopg", db, transport)`, `django_db_config(db, transport)` |
| Client | `connect(db, transport="auto" \| "tcp" \| "uds", user, timeout=30)` → `Connection`: `query`, `execute`, `cancel`, `close`, `tx_status`, `backend_pid`, `parameters`, `notices` |
| `QueryResult` | `columns`, `rows`, `command_tag`, `tx_status`, `rowcount`, `fetchone()`, `fetchall()`, `scalar()`, `dicts()` |
| `BloodgresError` | `sqlstate`, `message`, `severity`, `detail`, `hint`, `routine` |
| FastAPI | `bloodgres_lifespan(data_dir, db, …)`, `get_bloodgres`, `get_db`, `make_get_db(…)` |
| pytest fixtures | `bloodgres_server` (session), `bloodgres`, `bloodgres_url`, `bloodgres_conn`, `bloodgres_dir` |

SQLAlchemy with the default driver needs the hstore option:

```python
from sqlalchemy import create_engine, text

from bloodgres import Bloodgres

with Bloodgres.in_memory(db="app") as bg:
    engine = create_engine(bg.sqlalchemy_url("psycopg"), use_native_hstore=False)
    with engine.connect() as conn:
        print(conn.execute(text("SELECT 40 + 2")).scalar())  # 42
    engine.dispose()
```

### Go {#go}

Go 1.22; module `github.com/bloodgres/bloodgres/connectors/go` (`go get github.com/bloodgres/bloodgres/connectors/go@v0.6.2`); standard library only.

```go
package app

import (
	"context"
	"testing"

	bloodgres "github.com/bloodgres/bloodgres/connectors/go"
)

func TestInsert(t *testing.T) {
	srv := bloodgres.NewTestServer(t)
	conn, err := srv.Connect(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if _, err := conn.Exec("CREATE TABLE t (id INT PRIMARY KEY)"); err != nil {
		t.Fatal(err)
	}
	// Application code: pgxpool.New(ctx, srv.PgxDSN())
}
```

| Item | Members |
| --- | --- |
| `Options` | `DataDir`, `Database`, `Databases`, `BinaryPath`, `StartupTimeout` (default 15 s) |
| Start | `Start(ctx, opts)`, `NewTestServer(t, opts...)` |
| `Server` (all methods) | `TCPURL()`, `UDSURL()`, `DatabaseURL()`, `PgxDSN()` (the TCP URL), `UDSDSN()`, `Host()`, `Port()`, `Username()`, `Password()`, `Database()`, `SocketDir()`, `Connect(ctx)`, `Close()` |
| `Conn` | `DialPG(ctx, host, port, user, password, database)`; `Query(sql)`, `Exec(sql)`, `CancelQuery(ctx)`, `BackendPID()`, `TxStatus()`, `Close()` |
| `QueryResult` | `Columns`, `TypeOIDs`, `Rows` (`[][]*string`, `nil` = `NULL`), `CommandTag`, `Scalar()` |
| `PGError` | `Code`, `Message`, `Detail`, `Hint`, `Severity` |

### Java and Spring Boot {#java}

Java 11; `dev.bloodgres:bloodgres-java:0.6.2` (install `connectors/java` in your local Maven repository); JDK only.

```java
import dev.bloodgres.BloodgresConnection;
import dev.bloodgres.BloodgresServer;

public class Main {
    public static void main(String[] args) throws Exception {
        try (BloodgresServer server = BloodgresServer.inMemory("app");
             BloodgresConnection conn = server.connect()) {
            conn.execute("CREATE TABLE t (id INT PRIMARY KEY)");
            conn.execute("INSERT INTO t VALUES (1)");
            System.out.println(conn.query("SELECT count(*) FROM t").scalar()); // 1
            System.out.println(server.jdbcUrl()); // for the PostgreSQL JDBC driver
        }
    }
}
```

| Item | Members |
| --- | --- |
| `BloodgresServer` | `inMemory()`, `inMemory(db)`, `open(Path)`, `open(Path, db)`, `builder()`; `jdbcUrl`, `jdbcUsername`, `jdbcPassword`, `tcpUrl`, `udsUrl`, `databaseUrl`, `host`, `port`, `database`, `isAlive`, `connect`, `close` |
| `builder()` | `inMemory`, `dataDir`, `database`, `databases`, `binaryPath`, `startupTimeout`, `start` |
| `BloodgresConnection` | `connect`, `query`, `execute`, `cancelQuery`, `backendPid`, `backendSecretKey`, `transactionStatus`, `serverParameters`, `isClosed`, `close` |
| `QueryResult` | `columns`, `columnTypeOids`, `rows`, `rowCount`, `commandTag`, `scalar`, `rowsAsMaps` |
| `BloodgresException` | `sqlState`, `getSqlState`, `serverMessage`, `detail`, `hint`, `severity` |
| `dev.bloodgres.spring.BloodgresSpringSupport` | `springProperties(server)`, `flywayProperties(server)`, `registerDynamicProperties(server, registry::add)` |

With Spring Data JPA, set `spring.jpa.hibernate.ddl-auto=none` and create the tables with SQL.

### Kotlin {#kotlin}

JVM 11, Kotlin 2.0; `connectors/kotlin`.

```kotlin
import dev.bloodgres.Bloodgres

fun main() {
    Bloodgres.start { inMemory(); database("app") }.use { bg ->
        println(bg.jdbcUrl)
    }
}
```

| Item | Members |
| --- | --- |
| Start | `Bloodgres.start { … }` with `inMemory`, `dataDir`, `database`, `databases`, `binaryPath`, `startupTimeout`; `Bloodgres.inMemory(db)`, `Bloodgres.open(dir, db)` |
| `BloodgresInstance` | `host`, `port`, `username`, `password`, `database`, `tcpUrl`, `udsUrl`, `databaseUrl`, `jdbcUrl`, `r2dbcUrl`, `isAlive`, `springProperties`, `r2dbcSpringProperties`, `registerDynamicProperties`, `close` |
| JUnit 5 | `dev.bloodgres.junit5.BloodgresJUnit5Extension` |

### JavaScript and TypeScript servers {#js-connector}

Node 18; one file: `connectors/js-frameworks/pg_wire_client.mjs`; no dependencies.

```ts Template: Node with pg and Drizzle
import { Pool } from "pg";
import { drizzle } from "drizzle-orm/node-postgres";
import { BloodgresServer } from "./pg_wire_client.mjs";

const server = await BloodgresServer.open(".bloodgres/app", "app");
const pool = new Pool({ connectionString: server.tcpUrl });
await pool.query("CREATE TABLE IF NOT EXISTS docs (id BIGSERIAL PRIMARY KEY, title TEXT NOT NULL)");
const db = drizzle(pool);
// …
await pool.end();
await server.close();
```

| Item | Members |
| --- | --- |
| `BloodgresServer` | `start({ memory, dir, database, databases, binPath, startupTimeoutMs })`, `inMemory(db, options)`, `open(dir, db, options)`; `tcpUrl`, `udsUrl`, `databaseUrl`, `drizzleUrl`, `prismaUrl`, `isAlive`, `connect(db)`, `connectUds(db)`, `close()`, `await using` |
| `PgWireClient` | `connect({ host, port, path, user, password, database, … })`, `query(sql, { timeoutMs })`, `execute`, `cancelQuery`, `close` |
| Result | `columns`, `columnTypeOids`, `rows`, `rowObjects`, `commandTag`, `rowCount`, `scalar()` |
| `BloodgresError` | `code`, `sqlstate`, `serverMessage`, `detail`, `hint`, `severity`, `routine` |

In `connectors/js-frameworks/README.md`, the NestJS/TypeORM recipe does not work with this engine, and Prisma works without Prisma Migrate; see [compatibility](#drivers).

## Other languages {#other-languages}

Start the server, then give its TCP address to the normal driver. These recipes follow the repository and were not run for this page.

```sh
rm -f bloodgres.env
bloodgres serve --dir ./data --db app --ready-file bloodgres.env &
until [ -s bloodgres.env ]; do sleep 0.05; done
export BLOODGRES_TCP_URL="$(sed -n 's/^TCP_URL=//p' bloodgres.env)"
```

The URL is `postgres://postgres:TOKEN@127.0.0.1:PORT/app?sslmode=disable`. The port and the token change at each start.

```csharp Npgsql
using Npgsql;

var uri = new Uri(Environment.GetEnvironmentVariable("BLOODGRES_TCP_URL")!);
var cs = new NpgsqlConnectionStringBuilder
{
    Host = uri.Host,
    Port = uri.Port,
    Username = "postgres",
    Password = uri.UserInfo.Split(':', 2)[1],
    Database = uri.AbsolutePath.TrimStart('/'),
    SslMode = SslMode.Disable,
}.ConnectionString;
await using var source = NpgsqlDataSource.Create(cs);
```

```php PDO
<?php
$url = parse_url(getenv('BLOODGRES_TCP_URL'));
$dsn = sprintf('pgsql:host=%s;port=%d;dbname=%s;sslmode=disable',
    $url['host'], $url['port'], ltrim($url['path'], '/'));
$pdo = new PDO($dsn, $url['user'], $url['pass'], [PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION]);
```

```ruby pg gem
require "pg"

conn = PG.connect(ENV.fetch("BLOODGRES_TCP_URL"))
conn.exec_params("SELECT $1::int + 1 AS n", [41]) { |res| puts res[0]["n"] }
conn.close
```

```elixir Ecto
config :my_app, MyApp.Repo,
  url: System.fetch_env!("BLOODGRES_TCP_URL"),
  ssl: false,
  pool_size: 10
```

- Laravel for PHP: `DB_CONNECTION=pgsql` and `DATABASE_URL` with the TCP URL.
- Rails: `url: <%= ENV.fetch("BLOODGRES_TCP_URL") %>` in `config/database.yml`. ActiveRecord reads many catalog tables; expect missing ones.

## Test the connectors {#test-connectors}

```sh
BLOODGRES_LIB_DIR="$PWD/blood/target" BLOODGRES_BIN="$PWD/target/release/bloodgres" ./scripts/test-connectors.sh
```

Runs the C, C++, Python, Java and JavaScript suites. For Go, run `go test ./...` in `connectors/go`. The Kotlin connector has no test suite.
