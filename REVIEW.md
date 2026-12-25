# REVIEW.md — Bloodgres Code Review & Release Gate Checklist

Every PR, phase milestone, and multi-model review pass MUST audit changes against this checklist before merging or committing.

---

## 1. Correctness, MVCC & ACID Invariants

- [ ] **Snapshot Visibility:** `READ COMMITTED` takes a fresh snapshot per statement; `REPEATABLE READ` / `SERIALIZABLE` hold one transaction snapshot and return `40001` on concurrent write conflicts.
- [ ] **EPQ Lock-Wait Recheck:** Under `READ COMMITTED`, a session blocked on an uncommitted row lock wakes on holder commit/rollback, re-reads the latest committed tuple, and re-evaluates its `WHERE` predicate before mutating.
- [ ] **`FOR UPDATE SKIP LOCKED` & `NOWAIT`:** `SKIP LOCKED` skips rows locked by any other active XID without blocking; `NOWAIT` fails immediately with SQLSTATE `55P03`.
- [ ] **Transactional DDL:** `CREATE TABLE`, `ALTER TABLE`, `DROP TABLE`, `CREATE INDEX`, and `CREATE EXTENSION` inside `BEGIN ... ROLLBACK` leave zero residue in `pg_catalog` or storage, and `SAVEPOINT` / `ROLLBACK TO SAVEPOINT` restores exact prior state.
- [ ] **Aborted Transaction Gate (`25P02`):** Any SQL error inside an explicit transaction transitions the session to `'E'` (`InFailedSqlTransaction`) and rejects all commands except `ROLLBACK` / `ROLLBACK TO SAVEPOINT` / `COMMIT` (which rolls back).
- [ ] **Crash Safety (Phase 2+):** Redo-only WAL frames carry checksums; torn tail frames truncate cleanly on replay; `SimDisk` / `SimFs` crash tests pass with zero silent corruption.

---

## 2. Wire Protocol & Laravel Rust `0.5.0+` Compatibility

- [ ] **Pipelined Framing Safety:** Partial TCP/UDS reads return `NEED_MORE`; `WOULD_BLOCK` preserves earlier pipelined responses (`ParseComplete`/`BindComplete`) in `tx_buf` until `Execute` completes.
- [ ] **Binary Codecs (`format = 1`):** Verified byte-for-byte against `tokio-postgres 0.7` and `laravel-rust-database` 0.5.0 (`PG_EPOCH = 2000-01-01`, `JSONB` `0x01` prefix, `pgvector` `[u16 dim, u16 0, f32 BE...]`, `NUMERIC` base-10000 wire layout, `UUID` 16B, arrays).
- [ ] **OID-0 Parameter Inference:** Unnamed/named `Parse` with `param_oid = 0` infers exact column/operator OIDs for `ParameterDescription`.
- [ ] **Catalog Introspection:** `tokio-postgres` `TYPEINFO_QUERY` (`OPERATOR(pg_catalog.=)`), Laravel `refresh_database()` / `drop_all` (`POSTGRES_OBJECTS`), and AI SDK queries execute over real MVCC catalog metadata.
- [ ] **No Silent Semantic Drift:** Unsupported SQL syntax or operators MUST fail explicitly with `0A000` (`FeatureNotSupported`) rather than silently returning wrong rows.

---

## 3. FFI Safety, Security & Soundness (Blood Pre-Alpha Hardening)

- [ ] **Zero `unsafe` in Core:** `pkg/bloodgres` has zero `ffi` declarations and zero `std.Unsafe`.
- [ ] **Symbol Hygiene:** `nm -g --defined-only blood/target/libbloodgres.a` exports ONLY `bloodgres_*` symbols and the 5 prefixed runtime hooks (`--rt-prefix bloodgres`).
- [ ] **Trap Containment:** `BLOODGRES_TRAP = 0` is never used for success; every FFI call checks `status == 0` on the same OS thread before any `.await`, poisons the engine, and never crashes the host Tokio/Axum process.
- [ ] **No Traps on Untrusted SQL:** Malformed SQL, integer overflow (`i64::MAX + 1`), division by zero, oversized frames (`>64 MiB`), invalid UTF-8, or out-of-bounds parameter indices (`$999`) MUST return `PgError`—never trap!
- [ ] **Thread Registration:** Every Rust thread calling into Blood goes through `ensure_blood_thread()` (`bloodgres_thread_enter` / RAII `bloodgres_thread_leave`); session threads use an explicit 8 MiB stack (musl safety).
- [ ] **Socket Permissions:** Unix domain socket directories are created with mode `0700` and path length `< 90` bytes (below 107-byte `sun_path` limit). Loopback TCP uses ephemeral ports / local auth when exposed.
- [ ] **HashDoS Hygiene:** Untrusted map keys use seeded hashing (`std.SecureMap`) rather than unseeded `std.Map` in production lookup paths.

---

## 4. 10× Efficiency & Code-Density Gates

- [ ] **Cold Boot:** `< 2 ms` in-memory; COW snapshot branch `< 2 ms`.
- [ ] **Memory Efficiency:** 50 concurrent live sessions stay `< 25 MB` total RSS (vs. PG 16's 786 MB).
- [ ] **WAL Write Amplification:** Indexed 2-column `UPDATE`s stay `< 80 B/update` (≥ 10× less than PG 16's 797 B/update).
- [ ] **Binary Size Watch:** Track `libbloodgres.so` (`.text`, `.rodata`, `.blood_blame`), `libbloodgres.a`, and `bloodgres.oz.wasm` gz on every phase milestone. Flag any PR that spikes `.text` by >25 B/added-LOC.
- [ ] **Zero Compiler/Test Regressions:** `blood check --all-errors .`, `blood test .`, `cargo test --release`, and the Laravel Rust `0.5.0` AI SDK harness must all pass with 0 failures before commit + push.
