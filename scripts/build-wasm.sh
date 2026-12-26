#!/usr/bin/env bash
# Build the freestanding WebAssembly engine, optimize it, and copy it to the JS package.
#
#   blood/target/bloodgres.wasm      as linked
#   blood/target/bloodgres.oz.wasm   after wasm-opt -Oz
#   js/dist/bloodgres.oz.wasm        the same, for @bloodgres/bloodgres
#
# Needs blood, clang, node, wasm-opt (binaryen) and wasm-ld: $BLOOD_WASM_LD, or on the PATH, or the one
# that comes with rustup's toolchain.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export PATH="$HOME/.blood/bin:$PATH"
BLOOD_VERSION="0.0.23"

command -v blood >/dev/null || { echo "error: blood not found on PATH" >&2; exit 1; }
command -v wasm-opt >/dev/null || { echo "error: wasm-opt (binaryen) not found on PATH" >&2; exit 1; }
blood_ver="$(blood --version)"
case "$blood_ver" in
    *"$BLOOD_VERSION"*) ;;
    *) echo "error: expected Blood $BLOOD_VERSION, got: $blood_ver" >&2; exit 1 ;;
esac

if [ -z "${BLOOD_WASM_LD:-}" ]; then
    BLOOD_WASM_LD="$(command -v wasm-ld || true)"
fi
if [ -z "$BLOOD_WASM_LD" ] && command -v rustc >/dev/null; then
    host="$(rustc -vV | sed -n 's/^host: //p')"
    BLOOD_WASM_LD="$(rustc --print sysroot)/lib/rustlib/$host/bin/gcc-ld/wasm-ld"
fi
if [ ! -x "$BLOOD_WASM_LD" ]; then
    echo "error: no wasm-ld; install lld or set BLOOD_WASM_LD" >&2
    exit 1
fi
export BLOOD_WASM_LD

raw="$root/blood/target/bloodgres.wasm"
oz="$root/blood/target/bloodgres.oz.wasm"
mkdir -p "$root/blood/target" "$root/js/dist"

(cd "$root/blood" && blood build bloodgres_wasm --release --opt z \
    --target wasm32-unknown --emit cdylib -o target/bloodgres.wasm)

wasm-opt -Oz \
    --enable-simd --enable-bulk-memory --enable-sign-ext --enable-nontrapping-float-to-int \
    --enable-mutable-globals --enable-multivalue \
    "$raw" -o "$oz"

# The module must run anywhere, so it may not ask its host for anything.
node -e '
const names = WebAssembly.Module.imports(new WebAssembly.Module(require("fs").readFileSync(process.argv[1])))
if (names.length) { console.error("error: the module has imports:", names); process.exit(1) }
' "$oz"

cp "$oz" "$root/js/dist/bloodgres.oz.wasm"

size() { printf '%-24s %9d bytes\n' "$1" "$2"; }
size bloodgres.wasm "$(wc -c <"$raw")"
size bloodgres.oz.wasm "$(wc -c <"$oz")"
size bloodgres.oz.wasm.gz "$(gzip -9 -c "$oz" | wc -c)"
