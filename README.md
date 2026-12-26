<img src="assets/icon.svg" width="64" height="64" alt="Bloodgres">

# Bloodgres

**A clean-room, 10×-efficient, embeddable PostgreSQL-dialect database written in [Blood](https://github.com/anomalyco/blood).**

Bloodgres targets zero-fork drop-in compatibility with **Laravel for Rust (`0.5.0+`, including the AI SDK & `pgvector`)**, `tokio-postgres`, and standard PostgreSQL v3.0 clients—packaged as a Cargo crate (`bloodgres` + `bloodgres-sys`) with a freestanding WebAssembly target for npm/JSR.

---

## Why Bloodgres?

Legacy PostgreSQL's 1986 process-per-connection (`fork()`) and append-only heap architecture imposes massive overhead on embedded, local-first, edge, and CI test workloads.

### Live Head-to-Head Duel vs. PostgreSQL 16.16 + `pgvector 0.6.0` (`cargo run --release --example bench_vs_pg16`)

*Measured on Linux x86_64 (16 CPUs, ext4, Blood `0.0.23`, Rust `1.100.1`, PostgreSQL `16.16` with `shared_buffers=128MB`, `fsync=on`, `synchronous_commit=on`, `tokio-postgres` over Unix sockets):*

| Metric | Bloodgres `:memory:` | Bloodgres durable | PG 16.16 + `pgvector` | vs. PG 16 |
|---|---:|---:|---:|---:|
| **Cold Boot (new DB → `SELECT 1`)** | **0.93 ms** | **34.36 ms** | 10,670.50 ms (`initdb`+start) | **310× – 11,456× faster** |
| **Warm Restart (`SELECT 1`)** | — | **60.53 ms** | 334.64 ms | **5.5× faster** |
| **Test DB Branch (2,000 rows)** | **0.90 ms** | **0.43 ms** (in-mem branch) | 498.80 ms (`CREATE DB TEMPLATE`) | **555× – 1,164× faster** |
| **50 Concurrent Sessions Memory** | **9.31 MB** RSS / **6.07 MB** PSS | **9.15 MB** RSS / **5.94 MB** PSS | 755.86 MB RSS / 79.96 MB PSS (56 procs) | **82.6× less RSS / 13.5× less PSS** |
| **PK Lookup Latency (UDS, prepared)** | **24.9 µs** p50 / **44.5 µs** p99 | **48.2 µs** p50 / **77.7 µs** p99 | 68.5 µs p50 / 105.2 µs p99 | **1.4× – 2.75× faster** |
| **WAL / Indexed 2-Col `UPDATE`** | **27.0 B** (narrow) / **263 B** (200B bio) | **66.0 B** (narrow) / **263 B** (200B bio) | 797 B (narrow) / 684 B (post-ckpt 200B) | **2.6× – 29.5× less WAL** |
| **HNSW Top-10 (`2,000×64`, beam 128)** | **0.236 ms** p50 (`1.000` recall@10) | **0.248 ms** p50 (`1.000` recall@10) | 0.473 ms p50 (`0.998` recall@10) | **1.9× – 2.0× faster** (+ higher recall) |
| **HNSW Insert (`2,000×64`)** | **367 ms** | **372 ms** | 1,566 ms | **4.2× faster** |
| **`SKIP LOCKED` Queue (500 jobs, 8 workers)** | **2,963 jobs/s** | **1,273 jobs/s** *(WAL group commit)* | 1,173 jobs/s *(median of 7)* | **1.09× – 2.35× faster** |
| **Single Durable `UPDATE` (fsync)** | **0.075 ms** | **3.36 ms** *(prealloc + `fdatasync`)* | 4.33 ms *(median of 7)* | **1.29× faster** |
| **Staticlib / WASM Artifact** | **5.66 MB** `.a` (`1.06 MB` `.text`) / **441 KiB** gz WASM (0 imports) | **5.66 MB** `.a` | 10.55 MB `postgres` (~45 MB install) / ~3 MB gz PGlite | **~7–8× smaller** |

*Verified end-to-end against unmodified **Laravel for Rust `v0.5.0`** (`database-postgres`, `ai`, `search`): 43/43 AI SDK queries + 6/6 Phase 1 parity tests (`migrations!()`, `drop_all`, `refresh_database()`, `Decimal` binary base-10000, `JSONB` operators & `jsonb_set`, JOIN/GROUP BY/HAVING/`upsert`, `laravel::search` FTS + `ts_rank`, and 2,000×16 HNSW recall@10 = `1.000`), plus **205/205 Blood tests** (incl. `--asan` and **1,290 simulated power-cut crashes**).*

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
// In-memory (sub-millisecond startup & COW test branching for #[laravel::test])
use bloodgres::Server;
let server = Server::in_memory()?;
let url = server.url("app"); // 0700 Unix socket on Linux/macOS, auth-protected loopback TCP on Windows

// Persistent + multi-process shared directory (web server + queue worker + Artisan CLI)
let handle = bloodgres::shared("storage/bloodgres")?;
let url = handle.url("app");
```

### Usage in TypeScript / JavaScript (`npm` & `JSR` — `@bloodgres/bloodgres`)

```ts
import { Bloodgres } from "@bloodgres/bloodgres";

const db = await Bloodgres.create(); // 441 KiB gz zero-import WASM (~19 ms cold start, 11–14 µs PK lookup!)
db.exec(`
  CREATE EXTENSION IF NOT EXISTS vector;
  CREATE TABLE docs (id BIGSERIAL PRIMARY KEY, title TEXT, embedding vector(4));
  CREATE INDEX docs_emb ON docs USING hnsw (embedding vector_cosine_ops);
`);
db.query("INSERT INTO docs (title, embedding) VALUES ($1, $2::vector)", ["Napa", "[1,0,0,0]"]);
const hits = db.query("SELECT title FROM docs ORDER BY embedding <=> $1::vector LIMIT 5", ["[0.9,0.1,0,0]"]);

// Multi-session concurrency (FOR UPDATE SKIP LOCKED), COW branching & CRC32C image persistence:
const s2 = db.openSession();
const snap = db.snapshot();
const branch = db.branch(snap);
const bytes = db.dumpImage(); // Save to OPFS / IndexedDB / fs; restore with Bloodgres.fromImage(bytes)
```

See [docs/PACKAGING.md](docs/PACKAGING.md) for zero-Blood Cargo prebuilt crate distribution, platform support matrix, and CI release packaging.

---

## Repository Structure

```text
bloodgres/
├── blood/
│   ├── workspace.blood              # Pinned Blood 0.0.23 workspace
│   └── pkg/
│       ├── bloodgres/               # Pure-Blood core (0 unsafe, 0 FFI)
│       ├── bloodgres_cabi/          # Native @export("bloodgres_*") C ABI (--rt-prefix bloodgres)
│       └── bloodgres_wasm/          # Freestanding zero-import wasm32-unknown ABI
├── crates/
│   ├── bloodgres-sys/               # Raw C-ABI bindings + 4-tier prebuilt/offline/from-source build.rs
│   └── bloodgres/                   # Safe Rust API, UDS/TCP PG v3.0 server, flock owner, duel bench
├── js/                              # @bloodgres/bloodgres (npm & JSR, Node 18+ / Deno / Browser)
├── scripts/                         # build-native.sh, build-wasm.sh, package-prebuilt.sh
├── docs/PACKAGING.md                # Cargo prebuilt distribution, CI matrix & WASM packaging guide
├── corpus/
│   └── laravel_050_ai_corpus.sql    # Frozen SQL corpus captured from Laravel Rust 0.5.0 + AI SDK
├── AGENT.md                         # Engineering handbook & Blood 0.0.23 laws for agents/contributors
└── REVIEW.md                        # Adversarial review, ACID, security & density checklist
```

---

## Roadmap

- [x] **Phase 0:** Blood `0.0.23` staticlib (`--rt-prefix bloodgres`), trap containment, PG v3.0 binary wire + OID-0 inference, `pgvector` `<=>`, transactional DDL rollback, `SKIP LOCKED`, `READ COMMITTED` lock-wait recheck, COW snapshots, and unmodified Laravel Rust 0.5.0 + AI SDK (43/43 queries) verification.
- [x] **Phase 1:** Full joins, CTEs (`WITH` / `WITH RECURSIVE`), aggregates/`GROUP BY`/`HAVING`, `ON CONFLICT DO UPDATE`, real MVCC `pg_catalog` & Laravel `refresh_database()` / `drop_all` (`POSTGRES_OBJECTS`), exact base-10000 binary `NUMERIC` & 1-D arrays, `JSONB` operators & `jsonb_set`, full-text search (`to_tsvector`/`ts_rank`), secondary B-tree indexes, in-engine HNSW vector index, and `40P01` deadlock detection.
- [x] **Phase 2:** Durable 2-file storage (`db.bg` + `wal.bg`) over `std.sys.Fs`, CRC32C v2 salted redo WAL replay & atomic checkpointing, 708 simulated power-cut crash tests, authenticated loopback TCP, and multi-process `flock` directory ownership (`bloodgres::shared`).
- [x] **Phase 3:** O(1) MVCC visibility watermark, O(touched-tables) rollback/savepoints, prepared-statement PK fast path (`24.9 µs` UDS p50 / `0.52 µs` in-engine), zero-alloc HNSW layer search, −97 KB `.text` code-density trim, and reproducible live head-to-head duel (`examples/bench_vs_pg16.rs`) vs. PostgreSQL 16.16 + `pgvector 0.6.0`.
- [x] **Phase 4:** Zero-Blood Cargo prebuilt distribution (`crates/bloodgres-sys/build.rs`, `DOCS_RS` & musl verified), GitHub Actions CI & release workflows, and freestanding zero-import WASM (`@bloodgres/bloodgres` for npm & JSR, verified on Node 18 & Deno).
- [x] **Phase 5:** Leader/follower WAL group commit & 1 MiB WAL preallocation (durable `SKIP LOCKED` queue `1,273 jobs/s` and single durable commit `3.36 ms` beating PG 16.16; 1,290 simulated power-cut crashes), full foreign-key enforcement (`CASCADE`/`RESTRICT`/`SET NULL [(cols)]`), `DEFERRABLE` + `SET CONSTRAINTS`, partial & expression unique indexes + `NULLS NOT DISTINCT` + partial `ON CONFLICT WHERE`, custom session/tx GUCs, `COMMIT AND CHAIN`, savepoint lock release, `INTERVAL` + 73 IANA time zones + `AT TIME ZONE`/`EXTRACT`/`date_trunc`/`to_char`, POSIX regex (`~`/`regexp_replace`), Unicode case-folding + `unaccent` + `pg_trgm` (`similarity`) + Portuguese FTS, JSONB `-`/`||`/`jsonb_build_object`/`jsonb_path_query_array`, typed arrays, and table-free `DEFAULT` expressions.

## License

MIT
