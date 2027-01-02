#!/usr/bin/env bash
# Build the freestanding WebAssembly engine, optimize it, and copy it to the JS package.
#
#   blood/target/bloodgres.wasm      as linked
#   blood/target/bloodgres.oz.wasm   after wasm-opt and js/scripts/pack-wasm.mjs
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

# PL/pgSQL calls may nest 32 deep, and need more than 1 MiB of stack for that, which is what Blood
# asks for. Running out of it loses the whole instance. Blood has no option for the size, but the
# last one that wasm-ld is given counts. Pages of the stack that are never used are never committed.
#
# wasm-ld also compiles the module, from LLVM bitcode. Loop strength reduction keeps a pointer for every
# array a loop reads, which costs 20 KB of gzip here and wins no time.
stack_bytes=$((4 * 1024 * 1024))
tmp="$(mktemp -d "${TMPDIR:-/tmp}/bloodgres-wasm.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
cat >"$tmp/wasm-ld" <<'EOF'
#!/bin/sh
# shellcheck disable=SC2086
exec "$BLOODGRES_REAL_WASM_LD" "$@" -z "stack-size=$BLOODGRES_WASM_STACK_BYTES" --mllvm=-disable-lsr \
    ${BLOODGRES_WASM_TRAPS:+"$BLOODGRES_WASM_TRAPS"} $BLOODGRES_WASM_WRAPS
EOF
chmod +x "$tmp/wasm-ld"
export BLOODGRES_REAL_WASM_LD="$BLOOD_WASM_LD" BLOODGRES_WASM_STACK_BYTES="$stack_bytes"
export BLOODGRES_WASM_TRAPS="" BLOODGRES_WASM_WRAPS=""

# Each of the 8,000 places that can trap passes its own two numbers, the function and the place, to
# the trap. No host can see them but through __blood_last_trap_ptr, and they cost 40 KB of gzip: all
# that differs between two traps of a function is these numbers. So every trap of a kind passes zeros,
# which lets wasm-opt merge them. To get the numbers, build with BLOODGRES_WASM_TRAP_SITES=1.
if [ "${BLOODGRES_WASM_TRAP_SITES:-0}" != 1 ]; then
    for kind in bounds_check integer_overflow arena_out_of_memory utf8_boundary assertion_failed \
        requires_violation division_by_zero; do
        trap_fn="__blood_trap_${kind}_id"
        echo "_Noreturn void __real_$trap_fn(unsigned, unsigned);"
        echo "_Noreturn void __wrap_$trap_fn(unsigned fn, unsigned site) { __real_$trap_fn(0, 0); }"
        BLOODGRES_WASM_WRAPS="$BLOODGRES_WASM_WRAPS --wrap=$trap_fn"
    done >"$tmp/traps.c"
    BLOODGRES_WASM_TRAPS="$tmp/traps.o"
    clang --target=wasm32-unknown-unknown -Oz -ffreestanding -nostdlib -c "$tmp/traps.c" -o "$BLOODGRES_WASM_TRAPS"
fi

(cd "$root/blood" && BLOOD_WASM_LD="$tmp/wasm-ld" blood build bloodgres_wasm --release --opt z --lto full \
    --target wasm32-unknown --emit cdylib -o target/bloodgres.wasm)

node -e '
const [file, stack] = process.argv.slice(1)
const { exports } = new WebAssembly.Instance(new WebAssembly.Module(require("fs").readFileSync(file)))
if (exports.memory.buffer.byteLength <= Number(stack)) { console.error("error: the stack size was not applied"); process.exit(1) }
' "$raw" "$stack_bytes"

# Flattening undoes the nesting and the locals that LLVM chose, and the passes after it find better ones.
# Unlimited inlining of functions with one caller makes huge functions, which compress badly. The
# stack is at the bottom of memory, so nothing else lives in the first 1 KiB. Every wasm-opt from
# version 108 (Ubuntu 24.04) to 123 (CI) knows these options.
wasm-opt --flatten --rereloop -Oz -Oz --converge --one-caller-inline-max-function-size=10 \
    --low-memory-unused --zero-filled-memory \
    --enable-simd --enable-bulk-memory --enable-sign-ext --enable-nontrapping-float-to-int \
    --enable-mutable-globals --enable-multivalue \
    "$raw" -o "$tmp/opt.wasm"
node "$root/js/scripts/pack-wasm.mjs" "$tmp/opt.wasm" "$oz"

# The module must run anywhere, so it may not ask its host for anything.
node -e '
const names = WebAssembly.Module.imports(new WebAssembly.Module(require("fs").readFileSync(process.argv[1])))
if (names.length) { console.error("error: the module has imports:", names); process.exit(1) }
' "$oz"

cp "$oz" "$root/js/dist/bloodgres.oz.wasm"

size() { printf '%-24s %9d bytes\n' "$1" "$2"; }
size bloodgres.wasm "$(wc -c <"$raw")"
size bloodgres.oz.wasm "$(wc -c <"$oz")"
size bloodgres.oz.wasm.gz "$(gzip -9nc "$oz" | wc -c)"
