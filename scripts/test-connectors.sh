#!/usr/bin/env bash
# Run the live test suites of the Bloodgres connectors:
#   c       C11 in-process C ABI (-std=c11 -Wall -Wextra -Werror)
#   cpp     C++20 in-process C ABI (-std=c++20 -Wall -Wextra -Werror + CMake/CTest)
#   python  Python 3 zero-dependency PG v3.0 wire connector (unittest)
#   java    Java 11+ & Spring Boot connector (mvnw test, JUnit 5)
#   node    Node 18+ PG v3.0 wire connector (node --test)
#   go      Go 1.22+ connector (go vet + go test -race)
#   kotlin  Kotlin/JVM connector (gradlew build, JUnit 5; JDK 11 to 22)
#
# Usage:
#   scripts/test-connectors.sh [SUITE...]      (default: all of them)
#
# The Maven and Gradle wrappers download their pinned tool on first use. A missing compiler or
# runtime is an error, never a skipped suite.
#
# Environment overrides:
#   BLOODGRES_LIB_DIR  Directory containing libbloodgres.a and include/bloodgres.h
#                      (default: <repo>/blood/target; only for c and cpp)
#   BLOODGRES_BIN      Path to the compiled bloodgres CLI binary
#                      (default: <repo>/target/release/bloodgres)
#   CC                 C compiler (default: cc)
#   CXX                C++ compiler (default: c++)
#
# Runs on Linux and macOS (bash 3.2+ compatible) and removes all temporary build
# outputs on exit via trap.
set -euo pipefail

die() {
    echo "test-connectors: error: $*" >&2
    exit 1
}

usage() {
    awk 'NR > 1 { if (!/^#/) exit; sub(/^# ?/, ""); print }' "$0"
}

ALL_SUITES="c cpp python java node go kotlin"
SUITES=""
for arg in "$@"; do
    case "$arg" in
        -h | --help)
            usage
            exit 0
            ;;
        c | cpp | python | java | node | go | kotlin) SUITES="$SUITES $arg" ;;
        *) die "unknown suite: $arg (known: $ALL_SUITES)" ;;
    esac
done
[ -n "$SUITES" ] || SUITES=$ALL_SUITES

wants() {
    case " $SUITES " in
        *" $1 "*) return 0 ;;
        *) return 1 ;;
    esac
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

if wants c || wants cpp; then
    [ -d "$BLOODGRES_LIB_DIR" ] || die "BLOODGRES_LIB_DIR does not exist: $BLOODGRES_LIB_DIR"
    BLOODGRES_LIB_DIR="$(abs_dir "$BLOODGRES_LIB_DIR")"
    [ -f "$BLOODGRES_LIB_DIR/libbloodgres.a" ] || die "missing static library: $BLOODGRES_LIB_DIR/libbloodgres.a"
    [ -f "$BLOODGRES_LIB_DIR/include/bloodgres.h" ] || die "missing C header: $BLOODGRES_LIB_DIR/include/bloodgres.h"
fi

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

echo "=== Bloodgres connector suites: ${SUITES# } ==="
echo "BLOODGRES_LIB_DIR : $BLOODGRES_LIB_DIR"
echo "BLOODGRES_BIN     : $BLOODGRES_BIN"

test_c() {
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
}

test_cpp() {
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
        echo "--- cpp: CMake/CTest build ---"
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
}

test_python() {
    require_cmd python3
    cd "$ROOT/connectors/python"
    PYTHONDONTWRITEBYTECODE=1 python3 -B -m unittest discover -s tests -v
}

test_java() {
    require_cmd javac
    # Without unzip, mvnw takes the .tar.gz instead, which does not have the pinned checksum.
    require_cmd unzip
    cd "$ROOT/connectors/java"
    ./mvnw --batch-mode --no-transfer-progress test
}

test_node() {
    require_cmd node
    node --test "$ROOT/connectors/js-frameworks/test_pg_wire.mjs"
}

test_go() {
    require_cmd go
    cd "$ROOT/connectors/go"
    go vet ./...
    # The race detector needs cgo and so a C compiler. -count=1: a cached pass proves nothing.
    CGO_ENABLED=1 go test -race -count=1 -v ./...
}

test_kotlin() {
    require_cmd java
    cd "$ROOT/connectors/kotlin"
    # cleanTest: otherwise Gradle does not repeat tests whose Kotlin sources have not changed.
    ./gradlew --no-daemon --console=plain cleanTest build
}

for suite in $SUITES; do
    echo ""
    echo "--- $suite ---"
    # A subshell, for the directory changes. Not in a condition, which would turn off `set -e`.
    ("test_$suite")
done

echo ""
echo "=== CONNECTOR SUITES PASSED: ${SUITES# } ==="
