#!/usr/bin/env bash
# Run all live-testable Phase 8 Bloodgres connector verification suites:
#   1. C11 in-process C ABI (-std=c11 -Wall -Wextra -Werror)
#   2. C++20 in-process C ABI (-std=c++20 -Wall -Wextra -Werror + CMake/CTest)
#   3. Python 3 zero-dependency PG v3.0 wire connector (unittest)
#   4. Java 11+ & Spring Boot connector (javac --release 11 + java)
#   5. Node 18+ PG v3.0 wire connector (node --test)
#
# Usage:
#   scripts/test-connectors.sh
#
# Environment overrides:
#   BLOODGRES_LIB_DIR  Directory containing libbloodgres.a and include/bloodgres.h
#                      (default: <repo>/blood/target)
#   BLOODGRES_BIN      Path to the compiled bloodgres CLI binary
#                      (default: <repo>/target/release/bloodgres)
#   CC                 C compiler (default: cc)
#   CXX                C++ compiler (default: c++)
#
# Runs on Linux and macOS (bash 3.2+ compatible) and removes all temporary build
# outputs on exit via trap.
set -euo pipefail

if [ "${1:-}" = "-h" ] || [ "${1:-}" = "--help" ]; then
    sed -n '2,21p' "$0" | sed 's/^# \{0,1\}//'
    exit 0
fi
if [ $# -gt 0 ]; then
    echo "test-connectors: error: unknown argument: $1" >&2
    exit 1
fi

die() {
    echo "test-connectors: error: $*" >&2
    exit 1
}

require_cmd() {
    command -v "$1" >/dev/null 2>&1 || die "required command not found on PATH: $1"
}

abs_dir() {
    (cd "$1" && pwd)
}

abs_file() {
    local dir base
    dir="$(dirname "$1")"
    base="$(basename "$1")"
    printf '%s/%s\n' "$(cd "$dir" && pwd)" "$base"
}

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BLOODGRES_LIB_DIR="${BLOODGRES_LIB_DIR:-$ROOT/blood/target}"
BLOODGRES_BIN="${BLOODGRES_BIN:-$ROOT/target/release/bloodgres}"
CC="${CC:-cc}"
CXX="${CXX:-c++}"

[ -d "$BLOODGRES_LIB_DIR" ] || die "BLOODGRES_LIB_DIR does not exist: $BLOODGRES_LIB_DIR"
BLOODGRES_LIB_DIR="$(abs_dir "$BLOODGRES_LIB_DIR")"
[ -f "$BLOODGRES_LIB_DIR/libbloodgres.a" ] || die "missing static library: $BLOODGRES_LIB_DIR/libbloodgres.a"
[ -f "$BLOODGRES_LIB_DIR/include/bloodgres.h" ] || die "missing C header: $BLOODGRES_LIB_DIR/include/bloodgres.h"

[ -f "$BLOODGRES_BIN" ] || die "missing bloodgres binary: $BLOODGRES_BIN"
[ -x "$BLOODGRES_BIN" ] || die "bloodgres binary is not executable: $BLOODGRES_BIN"
BLOODGRES_BIN="$(abs_file "$BLOODGRES_BIN")"

export BLOODGRES_LIB_DIR
export BLOODGRES_BIN

TMP_BASE="${TMPDIR:-/tmp}"
TMP_BASE="${TMP_BASE%/}"
WORK_DIR="$(mktemp -d "${TMP_BASE}/bloodgres-connectors.XXXXXX")"

cleanup() {
    if [ -n "${WORK_DIR:-}" ] && [ -d "$WORK_DIR" ]; then
        rm -rf "$WORK_DIR"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

if [ "$(uname -s)" = "Darwin" ]; then
    LINK_LIBS=(-lpthread -lm)
else
    LINK_LIBS=(-lpthread -ldl -lm)
fi

echo "=== Bloodgres Phase 8 Connector Verification ==="
echo "BLOODGRES_LIB_DIR : $BLOODGRES_LIB_DIR"
echo "BLOODGRES_BIN     : $BLOODGRES_BIN"

# 1. C11 strict ISO
echo ""
echo "--- [1/5] C11 connector (-std=c11 -Wall -Wextra -Werror) ---"
require_cmd "$CC"
mkdir -p "$WORK_DIR/c11"
"$CC" -std=c11 -O2 -Wall -Wextra -Werror \
    -I"$ROOT/connectors/c" \
    -I"$BLOODGRES_LIB_DIR/include" \
    -o "$WORK_DIR/c11/example" \
    "$ROOT/connectors/c/example.c" \
    "$BLOODGRES_LIB_DIR/libbloodgres.a" \
    "${LINK_LIBS[@]}"
"$WORK_DIR/c11/example"

# 2. C++20 (+ CMake/CTest if cmake exists)
echo ""
echo "--- [2/5] C++20 connector (-std=c++20 -Wall -Wextra -Werror + CMake/CTest) ---"
require_cmd "$CXX"
mkdir -p "$WORK_DIR/cpp20"
"$CXX" -std=c++20 -O2 -Wall -Wextra -Werror \
    -I"$ROOT/connectors/cpp" \
    -I"$BLOODGRES_LIB_DIR/include" \
    -o "$WORK_DIR/cpp20/example" \
    "$ROOT/connectors/cpp/example.cpp" \
    "$BLOODGRES_LIB_DIR/libbloodgres.a" \
    "${LINK_LIBS[@]}"
"$WORK_DIR/cpp20/example"

if command -v cmake >/dev/null 2>&1; then
    echo "--- [2/5] C++20 CMake/CTest build ---"
    cmake -S "$ROOT/connectors/cpp" -B "$WORK_DIR/cpp-cmake" \
        -DBLOODGRES_LIB_DIR="$BLOODGRES_LIB_DIR" \
        -DBUILD_TESTING=ON
    cmake --build "$WORK_DIR/cpp-cmake"
    if command -v ctest >/dev/null 2>&1; then
        ctest --test-dir "$WORK_DIR/cpp-cmake" --output-on-failure
    else
        "$WORK_DIR/cpp-cmake/bloodgres_cpp_example"
    fi
else
    echo "note: cmake not found; skipping CMake/CTest sub-check"
fi

# 3. Python 3 unittest
echo ""
echo "--- [3/5] Python 3 connector (unittest) ---"
require_cmd python3
(
    cd "$ROOT/connectors/python"
    PYTHONDONTWRITEBYTECODE=1 python3 -B -m unittest discover -s tests -v
)

# 4. Java 11 javac --release 11 + java
echo ""
echo "--- [4/5] Java 11 connector (javac --release 11 + java) ---"
require_cmd javac
require_cmd java
mkdir -p "$WORK_DIR/java-classes"
JAVA_FILES=()
while IFS= read -r java_file; do
    JAVA_FILES+=("$java_file")
done < <(find "$ROOT/connectors/java/src" -name '*.java' | sort)
[ "${#JAVA_FILES[@]}" -gt 0 ] || die "no Java source files found under $ROOT/connectors/java/src"
javac --release 11 -d "$WORK_DIR/java-classes" "${JAVA_FILES[@]}"
java -cp "$WORK_DIR/java-classes" dev.bloodgres.BloodgresServerTest

# 5. Node 18 PG-wire node --test
echo ""
echo "--- [5/5] Node 18 PG-wire connector (node --test) ---"
require_cmd node
node --test "$ROOT/connectors/js-frameworks/test_pg_wire.mjs"

echo ""
echo "=== ALL 5 CONNECTOR SUITES PASSED ==="
