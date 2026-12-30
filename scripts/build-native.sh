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

# Compact Linux/ELF static archives by merging `.text.*`, `.rodata.__blood_*`, `.rodata..*` /
# `.rodata.qconst_*`, and `.data.rel.ro.*` micro-sections with `ld -r --force-group-allocation`
# (dissolving ~2,100 STB_LOCAL COMDAT groups that cannot deduplicate outside this archive),
# stripping unneeded local symbols and `.llvm_addrsig`, and clearing anonymous compiler-generated
# STB_LOCAL label names (`.L.*`, `.LCPI*`, `.lsite_*`, `.fn_*`) from `.strtab` while keeping all
# global/weak/undef exports and named function symbols intact. Skips Mach-O and degrades gracefully
# on cross-targets whose arch the host linker cannot process.
compact_archive() {
    local archive=$1 abs_archive before after saved tmp_dir members member
    [ -f "$archive" ] || return 0
    case "$TARGET" in
        *darwin* | *windows*) return 0 ;;
    esac
    if [ -z "$TARGET" ] && [ "$(uname -s)" = Darwin ]; then
        return 0
    fi

    local archiver=""
    if command -v ar >/dev/null 2>&1; then
        archiver=ar
    elif command -v llvm-ar >/dev/null 2>&1; then
        archiver=llvm-ar
    else
        return 0
    fi

    abs_archive="$(cd "$(dirname "$archive")" && pwd)/$(basename "$archive")"
    before=$(wc -c <"$abs_archive" | tr -d ' ')
    members=$("$archiver" t "$abs_archive" 2>/dev/null || true)
    [ -n "$members" ] || return 0

    tmp_dir=$(mktemp -d "${TMPDIR:-/tmp}/bloodgres-compact.XXXXXX")
    (
        trap 'rm -rf "$tmp_dir"' EXIT
        mkdir -p "$tmp_dir/extract" "$tmp_dir/out"
        (cd "$tmp_dir/extract" && "$archiver" x "$abs_archive")

        set --
        while IFS= read -r member; do
            [ -n "$member" ] || continue
            set -- "$@" "$member"
        done <<EOF
$members
EOF
        [ $# -gt 0 ] || exit 0

        has_elf=0
        for member in "$@"; do
            obj="$tmp_dir/extract/$member"
            [ -f "$obj" ] || continue
            magic=$(od -An -tx1 -N4 "$obj" | tr -d ' \t\r\n')
            if [ "$magic" = "7f454c46" ]; then
                has_elf=1
                break
            fi
        done
        [ "$has_elf" -eq 1 ] || exit 0

        cat >"$tmp_dir/merge_rodata.lds" <<'EOF'
SECTIONS
{
  .text 0 : { *(.text .text.*) }
  .rodata 0 : { *(.rodata .rodata..* .rodata.qconst_* .rodata.__blood_*) }
  .data.rel.ro 0 : { *(.data.rel.ro .data.rel.ro.*) }
}
EOF

        cat >"$tmp_dir/trim_local_strtab.py" <<'PYEOF'
import struct, sys

path, out_path = sys.argv[1], sys.argv[2]
data = open(path, "rb").read()
if len(data) < 64 or data[:4] != b"\x7fELF" or data[4] != 2 or data[5] != 1:
    sys.exit(2)

e_shoff = struct.unpack_from("<Q", data, 40)[0]
e_shentsize, e_shnum, e_shstrndx = struct.unpack_from("<HHH", data, 58)
if e_shentsize != 64 or e_shnum == 0 or e_shoff + e_shnum * 64 > len(data):
    sys.exit(2)

secs = [list(struct.unpack_from("<IIQQQQIIQQ", data, e_shoff + i * 64)) for i in range(e_shnum)]
sym_idx = [i for i, s in enumerate(secs) if s[1] == 2]
if len(sym_idx) != 1:
    sys.exit(2)
si = sym_idx[0]
ti = secs[si][6]
if ti == 0 or ti >= e_shnum or secs[ti][1] != 3:
    sys.exit(2)

sym_off, sym_sz, sym_ent = secs[si][4], secs[si][5], secs[si][9]
str_off, str_sz = secs[ti][4], secs[ti][5]
if sym_ent != 24 or sym_sz % 24 != 0:
    sys.exit(2)

orig_str = data[str_off:str_off + str_sz]
def get_name(off):
    if off == 0 or off >= len(orig_str):
        return b""
    end = orig_str.find(b"\x00", off)
    return orig_str[off:] if end < 0 else orig_str[off:end]

DROP_PREFIXES = (b".L.", b".LCPI", b".lsite_", b".fn_", b"qconst_", b"qfnthunk_")
new_str = bytearray(b"\x00")
str_map = {b"": 0}
new_sym = bytearray(sym_sz)
nsyms = sym_sz // 24

for k in range(nsyms):
    st_name, st_info, st_other, st_shndx, st_value, st_size = struct.unpack_from("<IBBHQQ", data, sym_off + k * 24)
    bind = st_info >> 4
    nm = get_name(st_name)
    if bind == 0 and st_shndx != 0 and st_shndx < 0xff00 and nm.startswith(DROP_PREFIXES):
        new_name = 0
    else:
        off = str_map.get(nm)
        if off is None:
            off = len(new_str)
            str_map[nm] = off
            new_str.extend(nm)
            new_str.append(0)
        new_name = off
    struct.pack_into("<IBBHQQ", new_sym, k * 24, new_name, st_info, st_other, st_shndx, st_value, st_size)

if len(new_str) >= str_sz:
    sys.exit(2)

# Rebuild file placing ELF header, then sections in original file-offset order, then section header table.
out = bytearray(data[:64])
order = sorted((i for i in range(e_shnum) if secs[i][1] != 0), key=lambda i: (secs[i][4], i))
for i in order:
    sh_type, sh_off, sh_sz, sh_align = secs[i][1], secs[i][4], secs[i][5], secs[i][8]
    if sh_type == 8:  # SHT_NOBITS occupies no file space
        secs[i][4] = len(out)
        continue
    align = sh_align if sh_align > 1 else 1
    pad = (-len(out)) % align
    if pad:
        out.extend(b"\x00" * pad)
    secs[i][4] = len(out)
    if i == si:
        out.extend(new_sym)
        secs[i][5] = len(new_sym)
    elif i == ti:
        out.extend(new_str)
        secs[i][5] = len(new_str)
    else:
        out.extend(data[sh_off:sh_off + sh_sz])

pad = (-len(out)) % 8
if pad:
    out.extend(b"\x00" * pad)
new_shoff = len(out)
struct.pack_into("<Q", out, 40, new_shoff)
for s in secs:
    out.extend(struct.pack("<IIQQQQIIQQ", *s))

with open(out_path, "wb") as f:
    f.write(out)
PYEOF

        linkers="ld ld.lld"
        strippers="strip llvm-strip"

        compacted=0
        for member in "$@"; do
            obj="$tmp_dir/extract/$member"
            dst="$tmp_dir/out/$member"
            [ -f "$obj" ] || continue
            magic=$(od -An -tx1 -N4 "$obj" | tr -d ' \t\r\n')
            if [ "$magic" != "7f454c46" ]; then
                cp "$obj" "$dst"
                continue
            fi

            cur="$obj"
            for tool in $linkers; do
                if command -v "$tool" >/dev/null 2>&1; then
                    if "$tool" -r --force-group-allocation -T "$tmp_dir/merge_rodata.lds" "$cur" -o "$tmp_dir/merged.o" 2>/dev/null &&
                        nm -g "$tmp_dir/merged.o" >/dev/null 2>&1; then
                        cur="$tmp_dir/merged.o"
                        compacted=1
                        break
                    fi
                    rm -f "$tmp_dir/merged.o"
                    if "$tool" -r -T "$tmp_dir/merge_rodata.lds" "$cur" -o "$tmp_dir/merged.o" 2>/dev/null &&
                        nm -g "$tmp_dir/merged.o" >/dev/null 2>&1; then
                        cur="$tmp_dir/merged.o"
                        compacted=1
                        break
                    fi
                    rm -f "$tmp_dir/merged.o"
                fi
            done
            cp "$cur" "$dst"
            rm -f "$tmp_dir/merged.o"

            for tool in $strippers; do
                if command -v "$tool" >/dev/null 2>&1; then
                    if "$tool" --strip-unneeded -R .llvm_addrsig "$dst" 2>/dev/null ||
                        "$tool" --strip-unneeded "$dst" 2>/dev/null; then
                        compacted=1
                        break
                    fi
                fi
            done

            if command -v python3 >/dev/null 2>&1 &&
                python3 "$tmp_dir/trim_local_strtab.py" "$dst" "$tmp_dir/trimmed.o" 2>/dev/null &&
                nm -g "$tmp_dir/trimmed.o" >/dev/null 2>&1; then
                mv "$tmp_dir/trimmed.o" "$dst"
                compacted=1
            else
                rm -f "$tmp_dir/trimmed.o"
            fi
        done

        if [ "$compacted" -eq 0 ]; then
            echo "compact : skipped (no compatible ELF linker/strip for ${TARGET:-host})"
            exit 0
        fi

        rm -f "$tmp_dir/out.a"
        (cd "$tmp_dir/out" && "$archiver" rcs "$tmp_dir/out.a" "$@")
        mv "$tmp_dir/out.a" "$abs_archive"
    )

    after=$(wc -c <"$abs_archive" | tr -d ' ')
    saved=$((before - after))
    if [ "$saved" -gt 0 ]; then
        echo "compact : $before -> $after bytes (-$saved bytes)"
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

compact_archive "$archive"

# In a subshell so that a rejected archive can be removed before anything links it.
if ! (check_archive "$archive"); then
    rm -f "$archive"
    die "removed the rejected archive"
fi
echo "built   : $BLOOD_DIR/$archive"
