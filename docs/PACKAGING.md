# Packaging and platform support

Bloodgres is written in Blood, but building a Rust program against it need not involve the Blood
compiler: `bloodgres-sys` links an already built native library. `cargo build` never downloads
one.

> **`v0.6.2` is released** on [GitHub Releases](https://github.com/bloodgres/bloodgres/releases/tag/v0.6.2) and the [Go module proxy](https://pkg.go.dev/github.com/bloodgres/bloodgres/connectors/go) (`connectors/go/v0.6.2`), with [crates.io](https://crates.io/crates/bloodgres) (`bloodgres`, `bloodgres-sys`, and 5 `bloodgres-lib-*` prebuilt crates), [npm](https://www.npmjs.com/package/@bloodgres/bloodgres) (`@bloodgres/bloodgres`), [JSR](https://jsr.io/@bloodgres/bloodgres), and [PyPI](https://pypi.org/project/bloodgres/) (`bloodgres`) manifests at `0.6.2`. On `bloodgres-sys` from crates.io, all 5 prebuilt platform crates (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-unknown-linux-musl`, `aarch64-apple-darwin`, `x86_64-pc-windows-msvc`) resolve automatically without a Blood compiler.

## Supplying the native library

`bloodgres-sys/build.rs` uses the first of these that applies.

| Order | Source | Use it when |
|---|---|---|
| 1 | `DOCS_RS` set: link nothing | Building documentation (docs.rs sets it) |
| 2 | `BLOODGRES_LIB_DIR` | You have the library in a directory |
| 3 | `BLOODGRES_PREBUILT_DIR` | You unpacked a prebuilt release tarball |
| 4 | `blood/target` in this repository | Developing Bloodgres locally (`./scripts/build-native.sh`) |
| 5 | `from-source` feature | A git checkout and Blood are available |
| 6 | `bloodgres-lib-<target>` crate dependency | Installing `bloodgres` from crates.io (automatic) |

A directory named by 2 or 3 that lacks the library is an error; the script does not fall back to
another source. All decisions follow the target being built for, not the host.

### `BLOODGRES_LIB_DIR`

```sh
BLOODGRES_LIB_DIR=/absolute/path/to/lib cargo build
```

Use an absolute path: a relative one is resolved from the `bloodgres-sys` directory. The directory
holds `libbloodgres.a` (Linux, macOS), `libbloodgres.dylib` (Intel macOS), or `bloodgres.dll`
with `bloodgres.dll.lib` or `bloodgres.lib` (Windows).

### Prebuilt packages

A release has one `bloodgres-lib-<target>-<version>.tar.gz` per target. Check it against the
release's `SHA256SUMS.txt`, unpack it and point at it:

```sh
sha256sum --ignore-missing -c SHA256SUMS.txt
tar -xzf bloodgres-lib-x86_64-unknown-linux-gnu-0.6.2.tar.gz
export BLOODGRES_PREBUILT_DIR="$PWD/bloodgres-lib-x86_64-unknown-linux-gnu"
```

The same directory is a Cargo crate. It links nothing itself; it hands its `lib` directory to
`bloodgres-sys` as build metadata (`DEP_BLOODGRES_PREBUILT_<TARGET>_LIB_DIR`). Cargo passes that
metadata only to direct dependents, so **adding the crate to your own application does nothing**.
It takes effect when `bloodgres-sys` depends on it. The published platform crates are declared as
target dependencies in `crates/bloodgres-sys/Cargo.toml`. Never add a target dependency for a new
platform before publishing its crate first: Cargo resolves the dependencies of every target, so a
missing crate breaks every build.

Each platform crate has its own `links` value (`bloodgres_prebuilt_<target>`), because Cargo
rejects two packages with the same value even behind different `cfg`s.

### `from-source`

```toml
bloodgres = { git = "https://github.com/bloodgres/bloodgres", features = ["from-source"] }
```

The build script runs `blood build ... --emit staticlib --rt-prefix bloodgres` into `OUT_DIR`. It
needs Blood `0.0.23` on `PATH` and Clang 16 or newer. It works for Linux and arm64 Apple targets
only, and only from a git or path dependency: the Blood sources are not in the published crate.
An archive already in `blood/target` is used first, even if the sources have changed since.

### Working in this repository

```sh
scripts/build-native.sh                     # blood/target/libbloodgres.a
cargo test --release -- --test-threads=1
```

For a cross build, `scripts/build-native.sh --target <triple>` writes to
`blood/target/<triple>/`, which is the only workspace directory a cross build reads. Cross-building
needs `lld`.

## Platform support

"Verified" means built, linked and tested. "CI" means a workflow covers it but has not yet run.

| Target | Library | Linked as | Status |
|---|---|---|---|
| `x86_64-unknown-linux-gnu` | `.a` | static, plus `pthread`, `dl`, `m` | Verified; prebuilt on crates.io & GitHub Releases |
| `aarch64-unknown-linux-gnu` | `.a` | static, plus `pthread`, `dl`, `m` | Built in release CI; prebuilt on crates.io & GitHub Releases |
| `x86_64-unknown-linux-musl` | `.a` | static | Verified on Alpine; experimental release job |
| `aarch64-unknown-linux-musl` | `.a` | static | Built in release CI; prebuilt on crates.io & GitHub Releases |
| `aarch64-apple-darwin` | `.a` | static | Verified in CI; prebuilt on crates.io & GitHub Releases |
| `x86_64-apple-darwin` | `.dylib` | dynamic | Experimental |
| `x86_64-pc-windows-msvc` | `.dll` | dynamic | Built in release CI; prebuilt on crates.io & GitHub Releases (experimental) |

Requirements of the built code, from Blood's own platform support:

- **Linux x86-64:** glibc 2.27 or newer (or musl), and an x86-64-v3 CPU (Intel Haswell, AMD Zen or
  newer). Older CPUs fail with an illegal instruction.
- **Linux arm64:** Armv8.2 with dot product (for example AWS Graviton2, Raspberry Pi 5).
- **macOS:** 15.0 or newer. Set `MACOSX_DEPLOYMENT_TARGET=15.0`; the build warns if you do not.

Notes on the experimental targets:

- **Intel macOS:** Blood `0.0.23` has neither an Intel toolchain nor Intel static libraries. The
  release job cross-builds a dylib on Apple Silicon. If someone supplies `libbloodgres.a`, the
  build script prefers it.
- **Windows:** Blood's Windows support is itself experimental and has no static libraries.
- **Dynamic libraries:** `cargo run` and `cargo test` find the library. A program you start or
  ship any other way needs the DLL next to it (or on `PATH`), or the dylib on an rpath
  (`@rpath/libbloodgres.dylib`).

### WebAssembly (npm and JSR)

The freestanding WebAssembly module is not a Cargo target. `scripts/build-wasm.sh` builds
`bloodgres.oz.wasm` for the npm and JSR packages under `js/`, and releases attach the module.

## Size budgets

| Artifact | Limit | Enforced by | Measured (x86-64 Linux, 0.6.2) |
|---|---|---|---|
| `libbloodgres.a` | < 10 MiB | `build-native.sh` | 6,542,746 bytes (6.24 MiB, ELF-compacted; `.text` 4,617,816 B / 4.40 MiB) |
| Platform `.crate` and `.tar.gz` | < 10 MiB | `package-prebuilt.sh` | ~2.7 MB |
| `bloodgres` CLI (stripped release) | — | `[profile.release]` `strip = "symbols"` | 8,528,512 bytes (8.13 MiB) |
| `bloodgres.oz.wasm`, gzipped | ≤ 1.60 MiB (`1677728` B) | CI `wasm-js` & `release` (`MAX_WASM_GZ_BYTES`) | 1,587.1 KiB (1.55 MiB / 1,625,202 B; `bloodgres.oz.wasm` 3,922,644 B / 3.74 MiB, 4 MiB stack, zero imports) |

crates.io's 10 MiB limit applies to the compressed `.crate`. Holding the uncompressed archive to
it as well leaves a wide margin. The WebAssembly gzipped budget (`MAX_WASM_GZ_BYTES=1677728`,
1.60 MiB) covers all of Phases 0–18 and `v0.6.2` at ~2× smaller than PGlite with zero imports.

## Symbol hygiene

Every library is built with `--rt-prefix bloodgres`, which renames Blood's embedding hooks and
hides its runtime, so that two Blood libraries can live in one program. `build-native.sh` fails if
any global symbol in the archive does not start with `bloodgres_`, and deletes the archive. To
check any archive:

```sh
scripts/build-native.sh --check-archive path/to/libbloodgres.a
```

The script also fails if `blood/pkg/bloodgres` contains unsafe or foreign-function code; that
belongs in `blood/pkg/bloodgres_cabi`. The Windows DLL's exports are not checked.

## Making a package and a release

```sh
scripts/build-native.sh
scripts/package-prebuilt.sh x86_64-unknown-linux-gnu   # writes target/prebuilt/
```

For a target other than the host, `package-prebuilt.sh` reads `blood/target/<triple>/` or the
directory given as its second argument.

Pushing a tag `v<version>` that matches `Cargo.toml` runs `.github/workflows/release.yml`, which
publishes the per-target packages, `bloodgres.oz.wasm` and `SHA256SUMS.txt` as a GitHub release.
An experimental target that fails is left out of the release.

No workflow publishes to crates.io. Publish in dependency order: the platform crates, then
`bloodgres-sys` (with `BLOODGRES_LIB_DIR` set, because `cargo publish` compiles the package), then
`bloodgres`.

### JS/TS package release preflight (`@bloodgres/bloodgres`)

Before publishing `@bloodgres/bloodgres` to npm or JSR:

1. Build the freestanding WebAssembly module and confirm the gzipped size stays within the
   `MAX_WASM_GZ_BYTES` budget (`<= 1.60 MiB`) and has zero host imports:
   ```sh
   scripts/build-wasm.sh
   ```
2. Regenerate and verify committed `js/dist/*.mjs` and `js/dist/*.d.ts` artifacts:
   ```sh
   cd js
   deno run --node-modules-dir=none --allow-read --allow-write --allow-env scripts/build.ts
   deno run --node-modules-dir=none --allow-read --allow-env scripts/build.ts --check
   ```
3. Run the full Node, Deno, and TypeScript verification suite (including OPFS persistence tests):
   ```sh
   node --test test/bloodgres.test.mjs
   deno test --node-modules-dir=none --allow-read test/bloodgres.deno.test.ts
   deno check src/mod.ts src/opfs.ts src/wire.ts
   ```
4. Dry-run package manifests before publishing:
   ```sh
   deno publish --dry-run
   npm pack --dry-run
   ```
