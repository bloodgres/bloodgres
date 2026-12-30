# AGENT.md — Bloodgres Engineering Handbook

This document is the authoritative operating manual for human contributors and AI coding agents working on **Bloodgres**. Follow every invariant below strictly.

---

## 1. Mission & Non-Negotiable Architecture Rules

- **Strategy B (Clean-Room Embedded PostgreSQL in Blood):** Never port C PostgreSQL line-by-line and never fall back to SQLite's loose 5-class type affinity.
- **Primary Target:** Unmodified **Laravel for Rust `0.5.0+`** (`features = ["database-postgres", "ai"]`, using `tokio-postgres 0.7` behind closed `DriverConn`).
- **10× Efficiency Goals (vs. PostgreSQL 16/17):**
  1. Sub-millisecond cold start & COW test branching (`< 2 ms` cold, `< 1 ms` branch).
  2. In-process multi-session MVCC (`~16 KB` per session, `>50×` lower RSS at 50–100 connections).
  3. Undo-log MVCC + 64-bit monotonic XIDs + clustered PK row ordering (zero `VACUUM FREEZE`, `>5–10×` lower update WAL write amplification).
  4. Compact bytecode expression VM + fast-path OLTP bypass (`< 50 µs` UDS lookup RTT; `< 15 µs` future in-process duplex).
  5. Strict binary size discipline (**≤ 20 native B/LOC** amortized at scale, **≤ 7 gz WASM B/LOC**, native `staticlib` under crates.io's 10 MB cap).
- **Zero `unsafe` in `pkg/bloodgres`:** All FFI lives exclusively in `pkg/bloodgres_cabi`. The core database package declares only host capabilities (`caps: [.Clock, .Fs, .Random, .Scheduler]`) and zero FFI symbols.
- **SQL Errors Are NEVER Blood Traps:** Arithmetic overflow (`22003`), bad input (`22P02`), missing tables (`42P01`), constraint violations (`23505`/`23502`/`23503`), serialization failures (`40001`), deadlocks (`40P01`), aborted transactions (`25P02`), stale cached plans (`0A000` + routine `RevalidateCachedQuery`), and unsupported SQL (`0A000`) MUST return structured `PgError` / `ErrorResponse` frames—never trigger Blood traps!

---

## 2. Blood `0.0.23` Language & Compiler Laws (Verified on This Machine)

Blood is pre-alpha (`0.0.23`, pinned). Always respect these exact syntax and ownership laws to avoid wasted compile loops:

1. **No `/* */` block comments:** Use `//` and `///` only.
2. **Mutability & Calling Conventions:**
   - `let` bindings are mutable by default (never write `let mut`).
   - Function params borrow by default. Mutated params require `mut x: T` in the signature **and** `f(mut x)` at call sites.
   - Owned/moved params require `move x: T` in the signature **and** `f(move x)` at call sites.
   - Tail calls to `fails { E }` functions MUST include `?` explicitly (`return foo()?` or `foo()?`).
3. **Pattern Matching & Linear Types:**
   - Never put `move` or `mut` inside patterns (write `match move x { .Some(v) => ... }`, never `.Some(move v)` or `.Some(mut v)`).
   - Leading-dot constructors inside `try { ... } catch { ... }` need explicit enum names (`Result.Ok(...)`, `Result.Err(...)`) when the expected type isn't inferred.
   - Linear structs (`EngineBox`, `SessionBox`, anything containing `Shared<Mutex<T>>`) cannot be disassembled field-by-field; destructure the whole struct at once (`let EngineBox { state, next_session_id } = move eb`).
4. **Numeric Literals & Checked Arithmetic:**
   - Always suffix ambiguous literals (`0u64`, `0i64`, `0u32`, `0u16`, `0u8`, `0i32`, `0.0f64`, `0.0f32`).
   - Checked `+`, `-`, `*` trap on overflow! Use `@overflow(wrap)` helper functions for SQL integer arithmetic (returning `SqlState.NumericOverflow` / `22003`) and for proven-safe loop counters to keep binary size compact.
   - Use `.len()` (method, never `.len`).
5. **Strings & UTF-8 Safety:**
   - `s.byte(i)` is safe ASCII byte indexing; `s[a..b]` traps on non-UTF-8 boundaries. Use `std.bytes.Bytes` (`push_byte`, `push_str`, `push_u32_be`, etc.) + `.to_str()?` when constructing strings from external bytes.
   - `s[a..b]` returns a borrowed `view str`; `.clone()` it if escaping a local scope.
6. **Concurrency & `Shared<Mutex<T>>`:**
   - `std/sync` has no `RwLock<T>`, and `Shared.with_mutex` bitwise-moves `T` onto the stack under the futex (`cell_load_at`/`cell_store_at`). Keep values stored inside `Mutex<T>` pointer-backed (`Vec`/`Bytes` headers, never giant inline `[u8; 8192]` arrays!).
   - Native FFI threads MUST call `bloodgres_thread_enter()` once before entering Blood and `bloodgres_thread_leave()` on thread exit (handled automatically by `crates/bloodgres/src/ffi.rs`'s `thread_local!` `ThreadGuard`).
7. **C ABI Trap Sentinel:**
   - `BLOODGRES_TRAP = 0` is RESERVED for Blood runtime traps. **NEVER return `0` for success** (`BLOODGRES_OK = 1`).
   - Always build staticlibs with `--rt-prefix bloodgres` so internal runtime symbols stay hidden and never collide with other Blood libraries or Rust crates.
   - Always check `status == 0` immediately on the same OS thread before any `.await`, read `bloodgres_last_trap_code()`/`msg()`, and poison the engine.

---

## 3. PostgreSQL & Laravel Rust 0.5.0 Wire Contract

- **Temporal Binary Epoch:** PostgreSQL binary `DATE` (`1082`), `TIMESTAMP` (`1114`), and `TIMESTAMPTZ` (`1184`) use **`2000-01-01`** (`PG_EPOCH_UNIX_MICROS = 946_684_800_000_000`), NOT Unix `1970-01-01`.
- **Binary `pgvector` (`OID 16385`):** `[dim: u16 BE][unused: u16 BE (0)][f32 BE; dim]`. Text form: `"[0.1,0.2,...]"`. Laravel's query builder binds vectors as `Value::Text` + `$N::vector` AND reads results as binary `pgvector` after `tokio-postgres` resolves OID `16385` via `pg_catalog.pg_type` (`TYPEINFO_QUERY` with `OPERATOR(pg_catalog.=)`).
- **Binary `JSONB` (`OID 3802`):** Version byte `0x01` followed by UTF-8 JSON bytes.
- **Binary `NUMERIC` (`OID 1700`):** `[ndigits: u16 BE][weight: i16 BE][sign: u16 BE (0x0000/0x4000/0xC000)][dscale: i16 BE][digits: u16 BE; ndigits]` in base `10,000`.
- **OID-0 Parameter Inference:** `laravel-rust-database` sends text, ULID, JSON, and vector parameters with `OID = 0`. `analyze_statement` MUST infer exact OIDs for `ParameterDescription`.
- **Handshake & Stale Plans:** Reply `'N'` to `SSLRequest`, accept `SET TIME ZONE 'UTC'`, answer empty-query ping with `EmptyQueryResponse ('I')`, and emit SQLSTATE `0A000` with routine `'R' = "RevalidateCachedQuery"` when DDL invalidates a cached named statement's result shape.
- **Unix Socket Paths:** Always keep socket paths well under Linux/macOS's 104-byte `sun_path` limit (e.g., atomic `0700` `/tmp/bg-<pid>-<8hex>/.s.PGSQL.<port>`), authenticate loopback TCP with a per-server 128-bit random token, and format URLs with a non-empty authority (`postgres://postgres@localhost:<port>/<db>?host=<dir>&sslmode=disable`) so `url::Url` in Laravel Rust accepts them.

---

## 4. Code-Density & Performance Rules

- Prefer **table-driven dispatch** and **bytecode VM opcodes** over monomorphized per-type closures or 50-branch `if/else` chains.
- Keep hot functions modular (avoid 300-line functions with dozens of `?` drop pads).
- When `FEED_WOULD_BLOCK` fires mid-pipeline (e.g., `Parse` + `Bind` already wrote to `tx_buf`, then `Execute` hits a row lock), leave `tx_buf` intact and return `(FEED_WOULD_BLOCK, 0)` so the full response flushes atomically once the lock clears.
- Never allocate per-row heap objects unnecessarily in scan loops; precompute sort keys (especially vector cosine distances!) before sorting.

---

## 5. Verification Commands (Must Pass Before Every Commit)

```bash
export PATH="$HOME/.blood/bin:$PATH"

# 1. Blood typecheck, lint & native unit tests
cd blood
blood check --all-errors .
blood test . --show-output

# 2. Rebuild prefixed staticlib & verify symbol hygiene (only bloodgres_* globals!)
blood build bloodgres_cabi --release --opt z --emit staticlib \
    --rt-prefix bloodgres \
    --emit-header target/include/bloodgres.h \
    -o target/libbloodgres.a
nm -g --defined-only target/libbloodgres.a

# 3. Rust/Tokio release tests & benchmarks
cd ..
cargo test --release -- --nocapture --test-threads=1

# 4. Website & documentation parity check (mandatory on every release)
node site/build.mjs --check
```

---

## 6. Release & Website/Documentation Rule (Mandatory for Every New Version)

Every new version release **MUST** update the website and documentation to reflect all changes introduced since the previous release before (or immediately upon) shipping:

1. **Website pages & partials (`site/src/`):** Update version badges (`site/src/partials/header.html`, `site/src/partials/footer.html`), home/guides/examples/architecture/roadmap pages (`site/src/*.html`), install snippets (`site/src/snippets/`), capability matrices, benchmark/size/test counts, and status/limitations sections to accurately reflect the new version.
2. **Reference documentation (`site/src/docs/*.md`):** Update every affected reference page (`applies_to`, `version()`, supported/rejected SQL/DDL/types/functions/PL/pgSQL/transactions/catalogs/storage/WASM/C-ABI/CLI tables) so newly shipped features are documented and removed from "Not yet" / "Rejected" lists.
3. **Top-level docs (`README.md`, `docs/PACKAGING.md`):** Update the release highlights, install commands, roadmap checkboxes, and measured artifact size budgets.
4. **Rebuild & verify:** Run `node site/build.mjs && node site/build.mjs --check` to regenerate `site/dist/`, `llms.txt`, and `llms-full.txt` and verify all internal links, anchors, SEO metadata, and guards pass with zero errors.
