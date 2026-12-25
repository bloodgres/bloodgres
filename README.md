<img src="assets/icon.svg" width="64" height="64" alt="Bloodgres">

# Bloodgres

**A clean-room, 10×-efficient, embeddable PostgreSQL-dialect database written in [Blood](https://github.com/anomalyco/blood).**

Bloodgres targets zero-fork drop-in compatibility with **Laravel for Rust (`0.5.0+`, including the AI SDK & `pgvector`)**, `tokio-postgres`, and standard PostgreSQL v3.0 clients—packaged as a Cargo crate (`bloodgres` + `bloodgres-sys`) with a freestanding WebAssembly target for npm/JSR.

---

## Why Bloodgres?

Legacy PostgreSQL's 1986 process-per-connection (`fork()`) and append-only heap architecture imposes massive overhead on embedded, local-first, edge, and CI test workloads:

| Metric | PostgreSQL 16.16 + `pgvector` *(measured)* | Bloodgres Phase 0 *(measured)* | Improvement |
|---|---:|---:|---:|
| **Cold Boot** | 30,499 ms (`initdb` + start) / 116 ms (warm) | **0.20 ms** (205 µs) | **580× – 150,000×** |
| **50 Concurrent Sessions RSS** | 786.39 MB (57 OS processes) | **12.84 MB** (single process) | **61.2× less RAM** |
| **1,000 Indexed `UPDATE`s WAL** | 797.4 KB (797.4 B/update) | **27.0 KB** (27.0 B/update) | **29.5× less WAL** |
| **2K-Row Test DB Branch** | ~200–2,000 ms (`CREATE DB` + migrate) | **0.95 ms** (COW snapshot branch) | **200×+ faster** |
| **PK Point Lookup RTT (UDS)** | ~250 µs | **53 µs p50 / 90 µs p99** | **~5× faster** |
| **Engine Artifact Size** | 10.55 MB `postgres` binary (~45 MB install) | **554 KB** `.so` / **132 KB** gz WASM | **19× smaller** |

*Measured on Linux x86_64 (Blood `0.0.23`, Rust `1.100.1`, PostgreSQL `16.16`, `tokio-postgres 0.7.19`). Verified end-to-end against unmodified **Laravel for Rust `v0.5.0`** (`database-postgres` + `ai`, 43/43 SQL queries passing in 17.20 ms including `ensure_vector_extension()`, `laravel::ai::tables!()`, HNSW index DDL, multi-turn AI conversations, tool calling, ownership checks, pruning, `similar_to`, `cosine_distance`, and `tools::similarity_search`).*

---

## Core Architectural Improvements Over Legacy PostgreSQL

1. **In-Process Multi-Session MVCC:** Lightweight ~16 KB `Session` state machines sharing a single `Catalog`, `PlanCache`, and `Engine`—supporting concurrent transactions, `FOR UPDATE SKIP LOCKED`, and Laravel's `outside_transaction()` without `fork()` bloat or PGlite's `--single` connection bottleneck.
2. **Undo-Log MVCC + 64-Bit Monotonic XIDs:** Latest committed rows live in-place in clustered primary-key order; uncommitted/historical versions live in a compact undo chain. Zero 32-bit XID wraparound, zero CLOG/SLRU, zero `VACUUM FREEZE`, and dramatically lower write amplification.
3. **Redo-Only Compact WAL:** Uncommitted writes stay out of the WAL; `COMMIT` flushes only compact changed-column deltas (no 8 KiB Full-Page-Image storms).
4. **Built-In `pgvector` + SIMD Cosine/L2 Distance:** Native `vector(N)` type (`OID 16385`), `CREATE EXTENSION IF NOT EXISTS vector`, binary `pgvector` wire encoding, and `<=>` / `<->` distance operators built straight into the core—zero external extension installs for Laravel Rust 0.5.0 AI apps.
5. **Protocol-Bytes C ABI (`--rt-prefix bloodgres`):** A minimal, trap-safe C ABI (`bloodgres_session_feed`) where Rust owns sockets (short `0700` Unix domain sockets + loopback TCP), dedicated per-session OS threads, and multi-process directory locks, with zero leaked internal Blood runtime symbols.
6. **Sub-Millisecond COW Test Branching:** `server.snapshot()` / `server.branch_server(snap)` clones migrated databases in <1 ms for parallel `#[laravel::test]` isolation.

---

## Quick Start

### Prerequisites (Building From Source)
- **Blood `0.0.23`** (`~/.blood/bin/blood`)
- **Rust `1.99+`** (`cargo`, edition 2024)
- **Clang `16+`** (and optional `wasm-ld` + `wasm-opt` for WebAssembly builds)

### Build & Test

```bash
# 1. Run native Blood tests & compile the prefixed staticlib
cd blood
blood test .
blood build bloodgres_cabi --release --opt z --emit staticlib \
    --rt-prefix bloodgres \
    --emit-header target/include/bloodgres.h \
    -o target/libbloodgres.a

# 2. Run Rust/Tokio integration tests & live PG-16 comparison benchmarks
cd ..
cargo test --release -- --nocapture --test-threads=1
```

### Usage in Laravel for Rust (`0.5.0+`)

```rust
use bloodgres::Server;
use laravel::config::database::ConnectionConfig;

let server = Server::in_memory()?;
let url = server.url("app"); // Unix socket on Linux/macOS, loopback TCP on Windows
// Pass `url` into Laravel's `ConnectionConfig::new(url)` with `features = ["database-postgres", "ai"]`!
```

---

## Repository Structure

```text
bloodgres/
├── blood/
│   ├── workspace.blood              # Pinned Blood 0.0.23 workspace
│   └── pkg/
│       ├── bloodgres/               # Pure-Blood core (0 unsafe, 0 FFI)
│       └── bloodgres_cabi/          # @export("bloodgres_*") C/WASM ABI
├── crates/
│   ├── bloodgres-sys/               # Raw C-ABI bindings + staticlib linker
│   └── bloodgres/                   # Safe Rust API, UDS/TCP PG v3.0 server, tests
├── corpus/
│   └── laravel_050_ai_corpus.sql    # Frozen SQL corpus captured from Laravel Rust 0.5.0 + AI SDK
├── AGENT.md                         # Engineering handbook & Blood 0.0.23 laws for agents/contributors
└── REVIEW.md                        # Adversarial review, ACID, security & density checklist
```

---

## Roadmap

- [x] **Phase 0:** Blood `0.0.23` staticlib (`--rt-prefix bloodgres`), trap containment, PG v3.0 binary wire + OID-0 inference, `pgvector` `<=>`, transactional DDL rollback, `SKIP LOCKED`, `READ COMMITTED` lock-wait recheck, COW snapshots, and unmodified Laravel Rust 0.5.0 + AI SDK (43/43 queries) verification.
- [ ] **Phase 1:** Full joins, CTEs (`WITH` / `WITH RECURSIVE`), aggregates/window functions, `ON CONFLICT DO UPDATE`, Laravel `refresh_database()` / `drop_all` (`POSTGRES_OBJECTS`), binary `NUMERIC` & arrays, JSONB operators, full-text search, secondary B-tree indexes, and in-engine HNSW vector index.
- [ ] **Phase 2:** Durable 2-file storage (`db.bg` + `wal.bg`) over `std.sys.Fs`, crash-safe redo WAL replay & checkpointing, multi-process `flock` socket owner (`bloodgres::shared`), and `SimDisk` deterministic power-cut verification.
- [ ] **Phase 3:** 10× optimization & code-density hardening pass (`.blood_blame` stripping, table-driven dispatch, benchmark duel vs. PostgreSQL 16 + `pgvector`).
- [ ] **Phase 4:** Zero-Blood Cargo distribution (prebuilt platform crates), CI matrix, and `@bloodgres/bloodgres` WASM package for npm & JSR.

## License

MIT
