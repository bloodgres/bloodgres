# Packaging and platform support

Bloodgres is written in Blood, but building a Rust program against it need not involve the Blood
compiler: `bloodgres-sys` links an already built native library. `cargo build` never downloads
one.

> **`v0.7.0` is released** on [GitHub Releases](https://github.com/bloodgres/bloodgres/releases/tag/v0.7.0) and the [Go module proxy](https://pkg.go.dev/github.com/bloodgres/bloodgres/connectors/go) (`connectors/go/v0.7.0`). The manifests in this repository say `0.7.0` for every package, but [crates.io](https://crates.io/crates/bloodgres) (`bloodgres`, `bloodgres-sys`, and 5 `bloodgres-lib-*` prebuilt crates), [npm](https://www.npmjs.com/package/@bloodgres/bloodgres), [JSR](https://jsr.io/@bloodgres/bloodgres), and [PyPI](https://pypi.org/project/bloodgres/) still serve `0.5.0`. So `bloodgres = "0.7.0"` does not resolve from crates.io: use the tag as a Git dependency together with a [prebuilt package](#prebuilt-packages), or [`from-source`](#from-source).

## Supplying the native library

`bloodgres-sys/build.rs` uses the first of these that applies.

| Order | Source | Use it when |
|---|---|---|
| 1 | `DOCS_RS` set: link nothing | Building documentation (docs.rs sets it) |
| 2 | `BLOODGRES_LIB_DIR` | You have the library in a directory |
| 3 | `BLOODGRES_PREBUILT_DIR` | You unpacked a prebuilt release tarball |
| 4 | `blood/target` in this repository | Developing Bloodgres locally (`./scripts/build-native.sh`) |
| 5 | `from-source` feature | A git checkout and Blood are available |
| 6 | `bloodgres-lib-<target>` crate dependency | `bloodgres-sys` depends on the crate for your target; see [below](#platform-crates) |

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
tar -xzf bloodgres-lib-x86_64-unknown-linux-gnu-0.7.0.tar.gz
export BLOODGRES_PREBUILT_DIR="$PWD/bloodgres-lib-x86_64-unknown-linux-gnu"
```

The same directory is a Cargo crate. It links nothing itself; it hands its `lib` directory to
`bloodgres-sys` as build metadata (`DEP_BLOODGRES_PREBUILT_<TARGET>_LIB_DIR`). Cargo passes that
metadata only to direct dependents, so **adding the crate to your own application does nothing**.
It takes effect when `bloodgres-sys` depends on it.

With a released library and the crate from the same tag, no Blood compiler is needed:

```toml
bloodgres = { git = "https://github.com/bloodgres/bloodgres", tag = "v0.7.0" }
```

### Platform crates

| `bloodgres-sys` | Platform crates it links by itself |
|---|---|
| `0.5.0` on crates.io | `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin` |
| This repository | None: the 5 target dependencies in `crates/bloodgres-sys/Cargo.toml` (those three, `aarch64-unknown-linux-musl` and `x86_64-pc-windows-msvc`) are commented out until the crates of the same version are on crates.io |

crates.io has all 5 of these platform crates at `0.5.0`, and none for `x86_64-unknown-linux-musl`. Never add a target dependency for a new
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
| `x86_64-unknown-linux-gnu` | `.a` | static, plus `pthread`, `dl`, `m` | Verified; in the `v0.7.0` release, with the CLI |
| `aarch64-unknown-linux-gnu` | `.a` | static, plus `pthread`, `dl`, `m` | Built in release CI; in the `v0.7.0` release, with the CLI |
| `x86_64-unknown-linux-musl` | `.a` | static | Verified on Alpine; in the `v0.7.0` release, with a static CLI for any Linux |
| `aarch64-unknown-linux-musl` | `.a` | static | Built and tested in release CI; in the `v0.7.0` release, with a static CLI |
| `aarch64-apple-darwin` | `.a` | static | Verified in CI. A release job of its own adds it to the release after the other files |
| `x86_64-apple-darwin` | `.dylib` | dynamic | Experimental; added by the same job if it can be built |
| `x86_64-pc-windows-msvc` | `.dll` | dynamic | Built in release CI; in the `v0.7.0` release (experimental) |

Requirements of the built code, from Blood's own platform support:

- **glibc:** the static library works with glibc 2.27 or newer when your program is linked on that
  system. The `bloodgres` CLI for `linux-gnu` in the release is linked on a newer system and needs
  **glibc 2.34** or newer on both architectures. The one for `linux-musl` is static and needs no
  glibc at all.
- **Linux x86-64:** glibc or musl, and an x86-64-v3 CPU (Intel Haswell, AMD Zen or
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

| Artifact | Limit | Enforced by | Measured (x86-64 Linux, 0.7.0) |
|---|---|---|---|
| `libbloodgres.a` | < 10 MiB | `build-native.sh` | 6,673,178 bytes (6.36 MiB, ELF-compacted; `.text` 4,783,528 B / 4.56 MiB) |
| Platform `.crate` and `.tar.gz` | < 10 MiB | `package-prebuilt.sh` | ~2.7 MB |
| `bloodgres` CLI (stripped release) | — | `[profile.release]` `strip = "symbols"` | 8,620,104 bytes (8.22 MiB) |
| `bloodgres.oz.wasm`, gzipped | ≤ 1.60 MiB (`1677728` B) | CI `wasm-js` & `release` (`MAX_WASM_GZ_BYTES`) | 1,624.7 KiB (1.59 MiB / 1,663,662 B; `bloodgres.oz.wasm` 4,166,336 B / 3.97 MiB, 4 MiB stack, zero imports) |

crates.io's 10 MiB limit applies to the compressed `.crate`. Holding the uncompressed archive to
it as well leaves a wide margin. The WebAssembly gzipped budget (`MAX_WASM_GZ_BYTES=1677728`,
1.60 MiB) covers all of Phases 0–18 and `v0.7.0` at ~1.8× smaller than PGlite with zero imports.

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
A target that fails is left out of the release if it is experimental.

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
