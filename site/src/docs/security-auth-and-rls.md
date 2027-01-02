---
title: Security, authentication and row-level security
description: Roles, GRANT and REVOKE, SET ROLE, privilege functions, row-level security, cleartext and SCRAM login, TLS 1.3, Unix socket trust, files on disk and connection limits in Bloodgres.
canonical_url: https://bloodgres.github.io/bloodgres/docs/security-auth-and-rls.md
order: 7
applies_to: Bloodgres engine 0.7.0 (Phases 0-18). Roles, grants and RLS work on every target; login, TLS and sockets belong to the native Rust server and CLI
scope: Role statements and options, object privileges, membership, RLS policies, authentication modes, channel binding, TLS, socket trust, credential files, admission limits
related: [rust-api-and-cli.md](rust-api-and-cli.md), [plpgsql-and-triggers.md](plpgsql-and-triggers.md), [wire-protocol-and-troubleshooting.md](wire-protocol-and-troubleshooting.md), [system-catalogs-and-gucs.md](system-catalogs-and-gucs.md)
sources: blood/pkg/bloodgres/src/security11.blood, blood/pkg/bloodgres/src/engine.blood, crates/bloodgres/src/auth.rs, crates/bloodgres/src/tls.rs, crates/bloodgres/src/server.rs, crates/bloodgres/src/shared.rs
---

# Security, authentication and row-level security

## Facts to know first {#key-facts}

| Fact | Consequence |
| --- | --- |
| The Unix socket trusts its peer | Whoever can open the socket logs in as **any** role with no password. Access is limited by the `0700` directory |
| Cleartext mode uses **one token for all users** | The password of a role is not read in cleartext mode. A role password only has effect with SCRAM |
| The server listens on `127.0.0.1` only | There is no option for another address. Remote access needs a tunnel or proxy that you run |
| The port is chosen by the system | There is no `--port`. Read it from the ready file or from `Server::port()` |
| `postgres` is the bootstrap superuser | It cannot be dropped (`2BP01`) |
| Superusers, owners without `FORCE`, and `BYPASSRLS` roles skip RLS | Test policies as an ordinary role |
| Embedded sessions (Rust `Engine::open_session`, WASM, C ABI) do no authentication | The host process is trusted; the user name of the startup message decides the role |

## Role statements {#roles}

```sql Template: role grammar
CREATE { ROLE | USER } name [WITH] option ...
ALTER  { ROLE | USER } name [WITH] option ...
ALTER  { ROLE | USER } name RENAME TO new_name
DROP   { ROLE | USER } [IF EXISTS] name [, ...]
```

`CREATE USER` is `CREATE ROLE ... LOGIN`.

| Option | Supported | Notes |
| --- | --- | --- |
| `SUPERUSER`, `CREATEDB`, `CREATEROLE`, `INHERIT`, `LOGIN`, `BYPASSRLS` and the `NO...` forms | yes | |
| `PASSWORD 'text'` | yes | Stored as a SCRAM-SHA-256 verifier with 4096 iterations, never as text |
| `PASSWORD 'SCRAM-SHA-256$...'` | yes | A ready verifier is stored as it is; a malformed one gives `22023` |
| `PASSWORD NULL` | yes | Removes the password |
| `CONNECTION LIMIT n` | yes | Exceeded: `53300` |
| `IN ROLE a, ...`, `ROLE a, ...`, `ADMIN a, ...` | yes, `CREATE` only | `ADMIN` gives the admin option |
| `VALID UNTIL` | no | `42601` |
| `REPLICATION` | no | `42601`. Streaming replication needs a superuser |
| `SYSID` | no | `42601` |
| `ALTER ROLE ... SET guc = value` / `RESET` | yes | Persisted and applied on connect; `ALTER DATABASE ... SET` is also supported |

| Situation | SQLSTATE |
| --- | --- |
| Role exists already | `42710` |
| Role does not exist | `42704` |
| Reserved name: `public`, `none`, or starting with `pg_` | `42939` |
| `DROP ROLE postgres`, or the role still owns objects or has grants | `2BP01` |
| Caller has no right to manage roles | `42501` |

```sql
CREATE ROLE staff NOLOGIN;
CREATE ROLE ana LOGIN PASSWORD 'secret' IN ROLE staff;
CREATE ROLE bob LOGIN CONNECTION LIMIT 5;
SELECT rolname, rolcanlogin FROM pg_roles WHERE rolname IN ('ana', 'staff') ORDER BY 1; -- => ana|t / staff|f
SELECT pg_has_role('ana', 'staff', 'member');              -- => t
CREATE ROLE pg_mine;                                       -- ERROR 42939
CREATE ROLE ana;                                           -- ERROR 42710
CREATE ROLE tmp LOGIN VALID UNTIL '2030-01-01';            -- ERROR 42601
ALTER ROLE ana SET work_mem = '8MB';                       -- Persisted per-role GUC default
```

## Switching the current role {#set-role}

| Statement | Behaviour |
| --- | --- |
| `SET ROLE name` | Needs membership or superuser: otherwise `42501`. Unknown role: `22023` |
| `SET ROLE NONE`, `RESET ROLE` | Back to the session user |
| `SET SESSION AUTHORIZATION name` | Superuser only: otherwise `42501` |
| `RESET SESSION AUTHORIZATION` | Back to the login user |
| `current_user`, `session_user` | The effective role and the session role |

## GRANT and REVOKE {#grant}

```sql Template: GRANT and REVOKE grammar
GRANT  privilege [, ...] ON object TO   { role | PUBLIC } [, ...] [WITH GRANT OPTION]
REVOKE [GRANT OPTION FOR] privilege [, ...] ON object FROM { role | PUBLIC } [, ...] [CASCADE | RESTRICT]
GRANT  role [, ...] TO   role [, ...] [WITH ADMIN OPTION]
REVOKE [ADMIN OPTION FOR] role [, ...] FROM role [, ...]
```

| Object | Privileges |
| --- | --- |
| `[TABLE] name`, `ALL TABLES IN SCHEMA s` | `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`, `REFERENCES`, `TRIGGER`, `ALL [PRIVILEGES]` |
| Column list `priv (col, ...) ON table` | `SELECT`, `INSERT`, `UPDATE`, `REFERENCES` |
| `SEQUENCE name`, `ALL SEQUENCES IN SCHEMA s` | `USAGE`, `SELECT`, `UPDATE`, `ALL` |
| `SCHEMA name` | `USAGE`, `CREATE`, `ALL` |
| `DATABASE name` | `CONNECT`, `CREATE`, `TEMPORARY`, `ALL` |
| `LARGE OBJECT oid` | `SELECT`, `UPDATE`, `ALL` |
| `FUNCTION \| PROCEDURE name(args)`, `ALL FUNCTIONS IN SCHEMA s` | `EXECUTE`, `ALL` |

| Not supported | SQLSTATE |
| --- | --- |
| `ON TYPE`, `ON DOMAIN`, `ON LANGUAGE` | `0A000` |
| `MAINTAIN` or any unknown privilege | `42601` |
| `GRANTED BY`, `WITH INHERIT` or `SET` for a membership | `42601` |
| Circular membership | `0LP01` |

Following PostgreSQL 15+ (CVE-2018-1058), `PUBLIC` does **not** have `CREATE` on schema `public` by default (only `USAGE`). Grant it explicitly when needed with `GRANT CREATE ON SCHEMA public TO role`. Role membership `REVOKE` enforces `RESTRICT` / `CASCADE` (`2BP01` on dependent privileges without `CASCADE`).

```sql
CREATE TABLE invoice (id int PRIMARY KEY, total numeric);
INSERT INTO invoice VALUES (1, 10);
CREATE ROLE reader;
SET ROLE reader;
SELECT * FROM invoice;                                     -- ERROR 42501
RESET ROLE;
GRANT SELECT ON invoice TO reader;
SET ROLE reader;
SELECT total FROM invoice;                                 -- => 10
UPDATE invoice SET total = 0;                              -- ERROR 42501
RESET ROLE;
GRANT SELECT (id) ON invoice TO reader;                    -- Column-level privilege
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
SET ROLE reader;
CREATE TABLE mine (id int);                                -- ERROR 42501
RESET ROLE;
```

## Privilege functions {#privilege-functions}

| Function | Privilege argument |
| --- | --- |
| `has_table_privilege([role,] table, privs)` | Comma list such as `'select, update'`: true when **any** is held |
| `has_schema_privilege([role,] schema, privs)` | `usage`, `create` |
| `has_sequence_privilege([role,] sequence, privs)` | `usage`, `select`, `update` |
| `has_function_privilege([role,] function, privs)` | `execute` |
| `pg_has_role([role,] role, mode)` | `member`, `usage`, `set` |
| `has_column_privilege([role,] table, column, privs)` | `select`, `insert`, `update`, `references`; `column` is a name or a number |
| `has_database_privilege([role,] database, privs)` | `connect`, `create`, `temp` |
| `has_any_column_privilege`, `has_type_privilege`, `has_language_privilege`, `has_parameter_privilege` | Do not exist: `42883` |

```sql
CREATE TABLE has_priv (id int);
CREATE ROLE checker;
GRANT SELECT ON has_priv TO checker;
SELECT has_table_privilege('checker', 'has_priv', 'select');          -- => t
SELECT has_table_privilege('checker', 'has_priv', 'update');          -- => f
SELECT has_column_privilege('checker', 'has_priv', 'id', 'select');   -- => t
SELECT has_table_privilege('checker', 'has_priv', 'select, update');  -- => t
```

## Row-level security {#rls}

```sql Template: policy grammar
ALTER TABLE t { ENABLE | DISABLE | FORCE | NO FORCE } ROW LEVEL SECURITY
CREATE POLICY name ON t [AS { PERMISSIVE | RESTRICTIVE }]
  [FOR { ALL | SELECT | INSERT | UPDATE | DELETE }] [TO { role | PUBLIC | CURRENT_USER } [, ...]]
  [USING (expr)] [WITH CHECK (expr)]
ALTER POLICY name ON t { RENAME TO new_name | [TO role, ...] [USING (expr)] [WITH CHECK (expr)] }
DROP POLICY [IF EXISTS] name ON t
```

| Rule | Detail |
| --- | --- |
| RLS on, no policy | No row is visible and no row can be written |
| Several permissive policies | Combined with `OR` |
| Restrictive policies | Combined with `AND`, and at least one permissive policy must pass |
| `USING` | Filters rows that are read, updated or deleted |
| `WITH CHECK` | Tests new rows; when it is absent, `USING` is used |
| `FOR INSERT` with `USING` | `42601` |
| `FOR SELECT` or `FOR DELETE` with `WITH CHECK` | `42601` |
| Subqueries in a policy | Supported |
| Row fails the check | `42501`, `new row violates row-level security policy for table "doc"` |
| `COPY table FROM` | Follows the policies |
| `COPY table TO` | `0A000` when a policy applies to you. Use `COPY (SELECT …) TO`, which follows the policies |
| Who bypasses | Superusers, `BYPASSRLS` roles, the table owner unless `FORCE` is set |
| Views | Read as the view owner, so policies of the caller do not apply. `security_invoker` is not supported (`42601`) |
| `SECURITY DEFINER` functions | Run as the function owner, so they can bypass policies |
| `SET row_security = off` | See [below](#row-security-setting) |

| Error | SQLSTATE |
| --- | --- |
| Policy exists already | `42710` |
| Policy does not exist | `42704` |
| Table does not exist | `42P01` |

### The row_security setting {#row-security-setting}

With `SET row_security = off`, a statement that a policy would filter fails with `42501` (`query would be affected by row-level security policy`) instead of leaving rows out. It **does not switch the policies off**. Roles that bypass the policies see no change. `pg_dump` uses it, so a dump is never partial without a message.

### Multi-tenant pattern {#tenant-pattern}

Set a custom setting for each transaction and read it with `current_setting(name, true)`, which gives `NULL` when the setting is absent.

```sql
CREATE TABLE doc (id int PRIMARY KEY, tenant int NOT NULL, body text);
INSERT INTO doc VALUES (1, 1, 'one'), (2, 2, 'two');
CREATE ROLE app;
GRANT SELECT, INSERT, UPDATE, DELETE ON doc TO app;
ALTER TABLE doc ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_only ON doc TO app
  USING (tenant = current_setting('app.tenant', true)::int)
  WITH CHECK (tenant = current_setting('app.tenant', true)::int);
SET ROLE app;
SELECT count(*) FROM doc;                                  -- => 0
BEGIN;
SET LOCAL app.tenant = '1';
SELECT body FROM doc;                                      -- => one
INSERT INTO doc VALUES (3, 2, 'other tenant');             -- ERROR 42501
ROLLBACK;
COPY doc TO STDOUT;                                        -- ERROR 0A000
SET row_security = off;
SELECT count(*) FROM doc;                                  -- ERROR 42501
RESET row_security;
RESET ROLE;
SELECT policyname, permissive, cmd FROM pg_policies;       -- => tenant_only|PERMISSIVE|ALL
```

DO NOT connect the application as `postgres`: a superuser skips every policy.

## Authentication modes {#auth-modes}

| Mode (CLI `--auth`) | Rust `AuthMode` | TCP login | TLS |
| --- | --- | --- | --- |
| `cleartext` (default) | `Cleartext` | Shared token for every user name | Optional |
| `scram-sha-256` | `ScramSha256` | Password of each role, checked against `pg_authid` | Optional |
| `scram-sha-256-plus` | `ScramSha256Plus` | Same, with channel binding required | Required |

| Path | Credential |
| --- | --- |
| Unix socket, every mode | None (peer trust) |
| TCP, cleartext | The token in `TCP_URL`: by default 32 random hexadecimal digits, new at every start |
| TCP, SCRAM, role `postgres` with no password set | The token |
| TCP, SCRAM, role `postgres` after `ALTER ROLE postgres PASSWORD '...'` | The new password. The token in `TCP_URL` stops working (`28P01`) |
| TCP, SCRAM, any other role | The role's own password. A role with no password cannot log in |

The CLI turns on the role lookup by itself for SCRAM modes. In Rust call `with_role_auth(true)`; without it only the token or `with_postgres_verifier` is used.

### Login errors {#login-errors}

| Cause | SQLSTATE | Message |
| --- | --- | --- |
| Wrong password or token; unknown role in SCRAM; role without a password | `28P01` | `password authentication failed` |
| Role has `NOLOGIN` | `28000` | `role is not permitted to log in` |
| Role does not exist (cleartext or socket, after roles are in use) | `28000` | |
| TLS is required and the client did not use it | `28000` | `no pg_hba.conf entry for host "127.0.0.1", no encryption` |
| Server requires `-PLUS` and the client chose plain SCRAM | `08P01` | `server requires SCRAM-SHA-256-PLUS channel binding` |
| Too many connections | `53300` | `sorry, too many clients already` |
| Bad startup packet | `08P01` | |

An unknown role gets the same exchange and error as a wrong password. Its fake salt comes from `scram_mock.key` (32 bytes, in the data directory), so it stays the same across restarts.

### SCRAM details {#scram}

| Property | Value |
| --- | --- |
| Mechanisms offered without TLS | `SCRAM-SHA-256` |
| Mechanisms offered with TLS | `SCRAM-SHA-256-PLUS`, `SCRAM-SHA-256` |
| Mechanisms offered in `-plus` mode | `SCRAM-SHA-256-PLUS` only |
| Channel binding type | `tls-server-end-point` (RFC 5929) |
| Iterations for new verifiers | 4096 by default; 4096 to 1,000,000 can be chosen |
| Iterations accepted in a stored verifier | Up to 10,000,000 |
| Salt | 16 random bytes; 1 to 128 accepted in a stored verifier |
| Password characters | ASCII only when Bloodgres makes the verifier. For other text, store a ready verifier |
| Longest password message | 1024 bytes |

## TLS {#tls}

| Property | Value |
| --- | --- |
| Version | TLS 1.3 only |
| Certificate and key | PEM files, at most 1 MiB each; key as PKCS#8, PKCS#1 or SEC1 |
| Key file permissions | Must not be readable by group or others, otherwise the server refuses to start |
| Client certificates | Not requested |
| Without a certificate | The server answers `N` to `SSLRequest` |
| `--require-tls` | Rejects unencrypted TCP; the Unix socket still works; `TCP_URL` is not printed |
| Ed25519 certificate | Works for TLS, but has no channel binding: `scram-sha-256-plus` refuses to start |

```sh Local test certificate and a server that requires TLS and channel binding
openssl req -x509 -newkey rsa:2048 -nodes -keyout key.pem -out cert.pem \
  -days 30 -subj /CN=localhost -addext subjectAltName=DNS:localhost,IP:127.0.0.1
chmod 600 key.pem
bloodgres serve --dir ./data --auth scram-sha-256-plus --require-tls \
  --tls-cert cert.pem --tls-key key.pem --ready-file ./bg.env
```

`TLS_URL` uses `sslmode=require`, which does not check the certificate. For a real check use `sslmode=verify-full` with `sslrootcert`.

## Files that hold secrets {#secret-files}

| File | Mode | Content |
| --- | --- | --- |
| Data directory | `0700` when Bloodgres creates it | An existing directory keeps its mode |
| `endpoint.meta` | `0600` | `pid`, `port`, the TCP token, `socket_dir`, `tls`, `require_tls`. Exists while the server runs |
| `scram_mock.key` | `0600` | Key for fake salts; made on first use of SCRAM |
| `cluster.id` | `0600` | System identifier for replication |
| Ready file (`--ready-file`) | `0600` | URLs with the token. Removed at shutdown |
| `db.bg`, `wal.bg`, snapshots, dumps | `0600` | All data. **No encryption at rest** |
| `/tmp/bg-<pid>-<hex>/` | `0700` | Holds `.s.PGSQL.<port>` |

DO NOT print `TCP_URL`, `TLS_URL` or the ready file into logs: they contain the token.

## Limits {#limits}

| Limit | Value | Change with | When exceeded |
| --- | --- | --- | --- |
| Sessions for each listener (`MAX_SESSIONS`) | 512 | Rust `max_sessions(n)`; no CLI flag | `53300` |
| Extra slots kept for cancel requests (`CANCEL_HEADROOM`) | 16 | fixed | Connection closed |
| Time to finish login (`auth_timeout`) | 10 s, at most 3600 s | Rust `auth_timeout(d)`; no CLI flag | Connection closed |
| Startup packet (`MAX_STARTUP_BYTES`) | 64 KiB | fixed | `08P01` |
| Password message | 1024 bytes | fixed | `08P01` |
| Response of one feed (`MAX_RESPONSE_BYTES`) | 64 MiB buffered | fixed | See [Rust API](rust-api-and-cli.md) |
| Client that does not read its answers | 10 s | fixed | Connection closed |
| Connections of one role | none | `CONNECTION LIMIT n` | `53300` |

## Who may do what {#superuser-only}

| Action | Needs |
| --- | --- |
| `CREATE DATABASE` | superuser or `CREATEDB` |
| `CREATE SCHEMA [IF NOT EXISTS] [AUTHORIZATION role]` | superuser, owner of the database, or a role with `CREATE ON DATABASE` (`42501` for plain login or `CREATEDB` roles); `AUTHORIZATION role` also requires membership in `role` (ability to `SET ROLE`) or superuser |
| `CREATE ROLE`, `ALTER ROLE`, `DROP ROLE` | superuser or `CREATEROLE` |
| `CREATE EXTENSION`, `DROP EXTENSION` | superuser (`42501`) for **all** extensions (including `pgcrypto`, `file_fdw`, `memory_fdw`, `citext`, `hstore`, `ltree`, `unaccent`, `pg_trgm`, `btree_gist`, `uuid-ossp`, and `vector`); matching PostgreSQL 18.7, `CREATE EXTENSION IF NOT EXISTS <already-installed>` skips and unknown extensions fail with `0A000` before the superuser check. Unlike PostgreSQL, the skip sends no notice |
| `CREATE` / `ALTER` / `DROP FOREIGN DATA WRAPPER`, `CREATE SERVER` | superuser (`42501`) |
| `ALTER` / `DROP SERVER`, `CREATE` / `ALTER` / `DROP USER MAPPING` | superuser or server owner (`42501`) |
| `CREATE` / `ALTER` / `DROP FOREIGN TABLE` | `CREATE` privilege on target schema plus superuser or server owner (`CREATE`); superuser or table owner (`ALTER`/`DROP`, and new owner must have server access on `OWNER TO`) |
| `pg_user_mappings.umoptions` visibility | superuser sees all options; non-superusers see only options for their own or `PUBLIC` mappings on servers they own (other rows' `umoptions` are masked to `NULL`, matching PostgreSQL 18) |
| `CHECKPOINT` | superuser |
| `SET shared_buffers`, `SET autovacuum`, read `archive_dir` | superuser |
| `pg_authid`, `pg_statistic` | superuser |
| Replication slots, `pg_switch_wal()`, walsender connections | superuser |
| Everything above without the right | `42501` |

## Not supported {#unsupported}

| Feature | Result |
| --- | --- |
| `pg_hba.conf`, LDAP, Kerberos, client certificates, MD5 passwords | Do not exist |
| `ALTER DEFAULT PRIVILEGES`, `REASSIGN OWNED`, `DROP OWNED`, `SECURITY LABEL` | Rejected; see [DDL](ddl-and-schema.md) |
| Password expiry (`VALID UNTIL`) | `42601` |
| Encryption at rest | Use an encrypted file system |
