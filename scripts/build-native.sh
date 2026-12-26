#!/usr/bin/env bash
# Build the native static library and check what would ship in it.
#
#   scripts/build-native.sh                        host: blood/target/libbloodgres.a
#   scripts/build-native.sh --target TRIPLE        cross: blood/target/TRIPLE/libbloodgres.a
#   scripts/build-native.sh --check-archive FILE   only the symbol and size checks on FILE
#
# Runs on Linux and macOS (including the bash 3.2 that macOS ships).
set -euo pipefail

BLOOD_VERSION=0.0.23
RT_PREFIX=bloodgres
MAX_ARCHIVE_BYTES=$((10 * 1024 * 1024))

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BLOOD_DIR="$ROOT/blood"
CORE_DIR="$BLOOD_DIR/pkg/bloodgres"

die() {
    echo "build-native: error: $*" >&2
    exit 1
}

# The core package must hold no unsafe code and no foreign interface: that all lives in
# pkg/bloodgres_cabi. String literals and `//` comments are removed before matching, because
# comments there say "zero `unsafe`".
check_core_is_safe() {
    local files file code hits found=0 count=0
    files=$(find "$CORE_DIR/src" -name '*.blood' | sort)
    [ -n "$files" ] || die "no Blood sources under $CORE_DIR/src"
    while IFS= read -r file; do
        count=$((count + 1))
        code=$(sed -E 's/"([^"\\]|\\.)*"//g; s://.*$::' "$file")
        hits=$(
            printf '%s\n' "$code" | grep -n -w -E 'unsafe|Unsafe|ffi|extern' || true
            printf '%s\n' "$code" | grep -n -E '@export|@c_fn|std\.os\.Libc' || true
        )
        if [ -n "$hits" ]; then
            printf '%s\n' "$hits" | sed "s|^|${file#"$ROOT"/}:|" >&2
            found=1
        fi
    done <<<"$files"
    if grep -n -w -E 'ffi|extern' "$CORE_DIR/package.blood" >/dev/null 2>&1; then
        echo "$CORE_DIR/package.blood: contains FFI block" >&2
        found=1
    fi
    [ "$found" -eq 0 ] || die "unsafe or FFI code in pkg/bloodgres"
    echo "core    : no unsafe or FFI in $count files under pkg/bloodgres/src"
}

text_bytes() {
    if size --version 2>/dev/null | grep GNU >/dev/null; then
        # GNU `size` counts read-only data as "text" in its default format, so sum .text*.
        size -A "$1" | awk '$1 ~ /^\.text(\.|$)/ { n += $2 } END { printf "%d", n }'
    else
        size -m "$1" | awk '/__text[):]/ { n += $NF } END { printf "%d", n }'
    fi
}

# Every global symbol a Blood library defines must carry the prefix, or two Blood libraries in
# one program would collide. Also enforces the size cap.
check_archive() {
    local archive=$1 listing symbols leaked name bytes total
    [ -f "$archive" ] || die "no such archive: $archive"

    if [ "$(uname -s)" = Darwin ]; then
        listing=$(nm -g -U "$archive") || die "nm failed on $archive"
        # Mach-O prefixes C symbols with an underscore.
        symbols=$(printf '%s\n' "$listing" | awk 'NF >= 3 { sub(/^_/, "", $NF); print $NF }')
    else
        listing=$(nm -g --defined-only "$archive") || die "nm failed on $archive"
        symbols=$(printf '%s\n' "$listing" | awk 'NF >= 3 { print $NF }')
    fi
    [ -n "$symbols" ] || die "no global symbols found in $archive (unreadable archive?)"

    leaked=$(printf '%s\n' "$symbols" | awk -v p="${RT_PREFIX}_" 'index($0, p) != 1')
    if [ -n "$leaked" ]; then
        total=$(printf '%s\n' "$leaked" | wc -l | tr -d ' ')
        echo "leaked symbols (first 20 of $total):" >&2
        printf '%s\n' "$leaked" | awk 'NR <= 20 { print "  " $0 }' >&2
        die "$archive exports $total symbol(s) outside ${RT_PREFIX}_*"
    fi
    for name in abi_version thread_enter session_feed last_trap_code; do
        printf '%s\n' "$symbols" | grep -x "${RT_PREFIX}_$name" >/dev/null ||
            die "$archive does not export ${RT_PREFIX}_$name"
    done
    total=$(printf '%s\n' "$symbols" | wc -l | tr -d ' ')
    echo "symbols : $total global, all ${RT_PREFIX}_*"

    bytes=$(wc -c <"$archive" | tr -d ' ')
    [ "$bytes" -lt "$MAX_ARCHIVE_BYTES" ] ||
        die "$archive is $bytes bytes; the limit is $MAX_ARCHIVE_BYTES"
    echo "archive : $bytes bytes (limit $MAX_ARCHIVE_BYTES)"
    echo ".text   : $(text_bytes "$archive") bytes"
}

TARGET=""
while [ $# -gt 0 ]; do
    case "$1" in
        --target)
            [ $# -ge 2 ] || die "--target needs a triple"
            TARGET=$2
            shift 2
            ;;
        --check-archive)
            [ $# -eq 2 ] || die "--check-archive takes one file and no other option"
            check_archive "$2"
            exit 0
            ;;
        -h | --help)
            sed -n '2,8p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *) die "unknown argument: $1" ;;
    esac
done

BLOOD=$(command -v blood || true)
[ -n "$BLOOD" ] || BLOOD="$HOME/.blood/bin/blood"
[ -x "$BLOOD" ] || die "Blood $BLOOD_VERSION not found (not on PATH or in ~/.blood/bin)"
version=$("$BLOOD" --version)
case "$version" in
    "blood $BLOOD_VERSION" | "blood $BLOOD_VERSION "*) ;;
    *) die "need Blood $BLOOD_VERSION, found: $version" ;;
esac
echo "blood   : $version"

check_core_is_safe

cd "$BLOOD_DIR"
"$BLOOD" check --all-errors .

out_dir=target
[ -z "$TARGET" ] || out_dir="target/$TARGET"
archive="$out_dir/libbloodgres.a"
mkdir -p "$out_dir" target/include
# A failed build must not leave an older archive behind to pass the checks.
rm -f "$archive"

set -- build bloodgres_cabi --release --opt z --emit staticlib --rt-prefix "$RT_PREFIX" \
    --emit-header target/include/bloodgres.h -o "$archive"
[ -z "$TARGET" ] || set -- "$@" --target "$TARGET"
"$BLOOD" "$@"

# In a subshell so that a rejected archive can be removed before anything links it.
if ! (check_archive "$archive"); then
    rm -f "$archive"
    die "removed the rejected archive"
fi
echo "built   : $BLOOD_DIR/$archive"
