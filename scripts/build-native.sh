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

# The names of the global symbols that the members of a Mach-O archive define.
macho_globals() {
    nm -g -U "$1" 2>/dev/null | awk 'NF == 3 { print $3 }' | sort
}

# Drop the names of local symbols from the members of a Mach-O archive with the `strip -x` of
# macOS, which keeps global symbols and relocations. The archive is replaced only if the new one
# defines the same globals, links and is smaller; whatever goes wrong before that leaves it as it was.
compact_macho_archive() {
    local archive=$1 abs_archive tmp_dir before after
    abs_archive="$(cd "$(dirname "$archive")" && pwd)/$(basename "$archive")"
    before=$(wc -c <"$abs_archive" | tr -d ' ')
    tmp_dir=$(mktemp -d "${TMPDIR:-/tmp}/bloodgres-compact.XXXXXX")
    if strip_macho_members "$abs_archive" "$tmp_dir" && [ "$(wc -c <"$tmp_dir/new.a")" -lt "$before" ]; then
        cat "$tmp_dir/new.a" >"$abs_archive"
        # The index may not be older than the file.
        ranlib "$abs_archive"
        after=$(wc -c <"$abs_archive" | tr -d ' ')
        echo "compact : $before -> $after bytes (Mach-O, local symbols stripped)"
    else
        echo "compact : Mach-O archive left as it was" >&2
    fi
    rm -rf "$tmp_dir"
}

# Write archive $1 without local symbols to $2/new.a. In a subshell, and each step is checked:
# `set -e` does nothing in what an `if` calls.
strip_macho_members() (
    abs_archive=$1 tmp_dir=$2
    skip() { echo "compact : Mach-O: $*" >&2; exit 1; }
    mkdir "$tmp_dir/members" && cd "$tmp_dir/members" || skip "no directory for the members"
    ar t "$abs_archive" | grep -v '^__\.SYMDEF' >"$tmp_dir/names" || skip "ar lists no members"
    # Two members of one name would overwrite each other here.
    [ -z "$(sort "$tmp_dir/names" | uniq -d)" ] || skip "two members have the same name"
    ar x "$abs_archive" || skip "ar cannot extract the members"
    set --
    while IFS= read -r member; do
        dst="$tmp_dir/members/$member"
        chmod u+rw "$dst" && strip -x "$dst" || skip "strip refuses $member"
        nm -g -U "$dst" >/dev/null || skip "nm cannot read the stripped $member"
        set -- "$@" "$member"
    done <"$tmp_dir/names"
    ar rcs "$tmp_dir/new.a" "$@" && ranlib "$tmp_dir/new.a" || skip "ar or ranlib fails"
    macho_globals "$abs_archive" >"$tmp_dir/globals.old" && macho_globals "$tmp_dir/new.a" >"$tmp_dir/globals.new" || skip "nm fails"
    [ -s "$tmp_dir/globals.old" ] && cmp -s "$tmp_dir/globals.old" "$tmp_dir/globals.new" || skip "the global symbols are not the same"
    # A relocation whose local symbol is gone shows in no list of symbols, but no linker takes it. It is
    # given the members, from which it learns the architecture, and not the archive.
    ld -r -o "$tmp_dir/linked.o" "$@" >"$tmp_dir/ld.log" 2>&1 || skip "the stripped members do not link: $(head -3 "$tmp_dir/ld.log")"
)

# Compact Linux/ELF static archives by merging `.text.*`, `.rodata.__blood_*`, `.rodata..*` /
# `.rodata.qconst_*`, and `.data.rel.ro.*` micro-sections with `ld -r --force-group-allocation`
# (dissolving ~2,100 STB_LOCAL COMDAT groups that cannot deduplicate outside this archive),
# and stripping unneeded local symbols and `.llvm_addrsig`. On x86-64, compact_elf.py then merges
# strings and applies the relocations within a section, which are most of them; elsewhere, or if it
# meets something it does not know, only the names of local symbols go. Exports and undefined
# symbols stay as they are, and so do the strings in trap messages. Mach-O archives go to
# compact_macho_archive. Degrades gracefully on cross-targets whose arch the host linker cannot process.
compact_archive() {
    local archive=$1 abs_archive before after saved tmp_dir members member
    [ -f "$archive" ] || return 0
    case "$TARGET" in
        *windows*) return 0 ;;
        "" | *darwin*)
            if [ "$(uname -s)" = Darwin ]; then
                compact_macho_archive "$archive"
                return 0
            fi
            [ -z "$TARGET" ] || return 0
            ;;
    esac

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

new_str = bytearray(b"\x00")
str_map = {b"": 0}
new_sym = bytearray(sym_sz)
nsyms = sym_sz // 24

for k in range(nsyms):
    st_name, st_info, st_other, st_shndx, st_value, st_size = struct.unpack_from("<IBBHQQ", data, sym_off + k * 24)
    bind = st_info >> 4
    nm = get_name(st_name)
    # Mapping symbols of AArch64 ($x, $d) have a meaning to linkers; no other local name does.
    if bind == 0 and st_shndx != 0 and st_shndx < 0xff00 and not nm.startswith(b"$"):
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

        cat >"$tmp_dir/compact_elf.py" <<'PYEOF'
# Make a relocatable x86-64 or AArch64 object smaller without changing what it links to. By now
# `ld -r` has put all code in one .text and all constants in one .rodata, so much of what is left
# for the next linker is already known:
#
#   - Strings go into .rodata, each one once, and only if something refers to them. `ld -r` neither
#     merges equal strings nor drops unused ones; most of .blood_blame is unused.
#   - The location of a trap says numeric.blood:42 and not pkg/bloodgres/src/numeric.blood:42. There
#     are ten thousand of them.
#   - Distances within a section are final. Those relocations are applied and dropped.
#   - Other relocations against a local symbol refer to its section instead, and the symbol goes.
#
# Exports, undefined symbols, AArch64 mapping symbols ($x/$d), and relocations that need their symbol
# (TLS, GOT) stay as they are. Exits with 3 and a reason if the object holds anything unexpected.
import re
import struct
import sys

EM_X86_64, EM_AARCH64 = 62, 183
SHT_PROGBITS, SHT_SYMTAB, SHT_STRTAB, SHT_RELA, SHT_NOBITS = 1, 2, 3, 4, 8
SHT_LLVM_ADDRSIG = 0x6fff4c03
SHT_OTHER_KNOWN = {0, 7, 14, 15, 16}  # null, note, init/fini/preinit arrays
SHF_WRITE, SHF_EXEC, SHF_MERGE, SHF_STRINGS = 1, 4, 16, 32
STT_SECTION, STT_TLS, STT_GNU_IFUNC = 3, 6, 10

# x86-64 relocations
R_X86_64_64, R_X86_64_PC32, R_X86_64_PLT32 = 1, 2, 4
X86_KEEPS_SYMBOL = {9, 19, 20, 21, 22, 23, 41, 42}  # GOTPCREL(X), TLSGD, TLSLD, DTPOFF32, GOTTPOFF, TPOFF32

# AArch64 relocations
R_AARCH64_ABS64, R_AARCH64_PREL32 = 257, 261
R_AARCH64_ADR_PREL_PG_HI21, R_AARCH64_ADR_PREL_PG_HI21_NC = 275, 276
R_AARCH64_ADD_ABS_LO12_NC, R_AARCH64_LDST8_ABS_LO12_NC = 277, 278
R_AARCH64_JUMP26, R_AARCH64_CALL26 = 282, 283
R_AARCH64_LDST16_ABS_LO12_NC, R_AARCH64_LDST32_ABS_LO12_NC = 284, 285
R_AARCH64_LDST64_ABS_LO12_NC, R_AARCH64_LDST128_ABS_LO12_NC = 286, 299
AARCH64_REWRITABLE = {
    R_AARCH64_ABS64, R_AARCH64_PREL32,
    R_AARCH64_ADR_PREL_PG_HI21, R_AARCH64_ADR_PREL_PG_HI21_NC,
    R_AARCH64_ADD_ABS_LO12_NC, R_AARCH64_LDST8_ABS_LO12_NC,
    R_AARCH64_JUMP26, R_AARCH64_CALL26,
    R_AARCH64_LDST16_ABS_LO12_NC, R_AARCH64_LDST32_ABS_LO12_NC,
    R_AARCH64_LDST64_ABS_LO12_NC, R_AARCH64_LDST128_ABS_LO12_NC,
}
AARCH64_ALIGNED_LDST = {
    R_AARCH64_LDST16_ABS_LO12_NC, R_AARCH64_LDST32_ABS_LO12_NC,
    R_AARCH64_LDST64_ABS_LO12_NC, R_AARCH64_LDST128_ABS_LO12_NC,
}
AARCH64_KEEPS_SYMBOL = {311, 312} | set(range(512, 574))  # GOT and TLS relocations

LOCATION_DIR = b"pkg/bloodgres/src/"
LOCATION = re.compile(LOCATION_DIR + rb"\w+\.blood:[0-9:]+\0")

NAME, TYPE, FLAGS, ADDR, OFFSET, SIZE, LINK, INFO, ALIGN, ENTSIZE = range(10)


def unsupported(why):
    print(why)
    sys.exit(3)


def read_object(path):
    data = open(path, "rb").read()
    if len(data) < 64 or data[:6] != b"\x7fELF\x02\x01":
        unsupported("not a little-endian ELF64 object")
    e_type, e_machine = struct.unpack_from("<HH", data, 16)
    if e_type != 1 or e_machine not in (EM_X86_64, EM_AARCH64):
        unsupported("not a relocatable x86-64 or AArch64 object")
    shoff = struct.unpack_from("<Q", data, 40)[0]
    shentsize, shnum, shstrndx = struct.unpack_from("<HHH", data, 58)
    if shentsize != 64 or shnum == 0:
        unsupported("unusual section header table")
    secs = [list(struct.unpack_from("<IIQQQQIIQQ", data, shoff + i * 64)) for i in range(shnum)]
    body = [bytearray() if s[TYPE] == SHT_NOBITS else bytearray(data[s[OFFSET]:s[OFFSET] + s[SIZE]]) for s in secs]
    return data[:64], e_machine, secs, body, shstrndx


def main(path, out_path):
    header, machine, secs, body, shstrndx = read_object(path)
    for s in secs:
        if s[TYPE] not in SHT_OTHER_KNOWN | {SHT_PROGBITS, SHT_SYMTAB, SHT_STRTAB, SHT_RELA, SHT_NOBITS, SHT_LLVM_ADDRSIG}:
            unsupported("section of type %#x" % s[TYPE])
    symtabs = [i for i, s in enumerate(secs) if s[TYPE] == SHT_SYMTAB]
    if len(symtabs) != 1:
        unsupported("%d symbol tables" % len(symtabs))
    symtab = symtabs[0]
    strtab = secs[symtab][LINK]
    syms = [struct.unpack_from("<IBBHQQ", body[symtab], at) for at in range(0, len(body[symtab]), 24)]

    def cstr(table, at):
        return bytes(table[at:table.index(0, at)])

    names = [cstr(body[shstrndx], s[NAME]) for s in secs]
    if names.count(b".rodata") != 1:
        unsupported("no single .rodata")
    rodata = names.index(b".rodata")

    def is_strings(s):
        return s[TYPE] == SHT_PROGBITS and s[FLAGS] & (SHF_MERGE | SHF_STRINGS | SHF_WRITE) == SHF_MERGE | SHF_STRINGS and s[ENTSIZE] == 1

    string_secs = [i for i, s in enumerate(secs) if is_strings(s)]
    addrsig_secs = {i for i, s in enumerate(secs) if s[TYPE] == SHT_LLVM_ADDRSIG}
    relas = [[i, s[INFO], [struct.unpack_from("<QQq", body[i], at) for at in range(0, s[SIZE], 24)]]
             for i, s in enumerate(secs) if s[TYPE] == SHT_RELA]

    # Cut the string sections into strings. `piece_of[sec]` maps each byte to the start of its string.
    piece_of = {}
    for i in string_secs:
        if body[i] and body[i][-1] != 0:
            unsupported("unterminated string in %s" % names[i].decode())
        starts, at = [], 0
        for text in bytes(body[i]).split(b"\0")[:-1]:
            starts.extend([at] * (len(text) + 1))
            at += len(text) + 1
        piece_of[i] = starts
    for nm_off, info, _, shndx, value, size in syms:
        if shndx in piece_of and info & 15 != STT_SECTION:
            # AArch64 emits zero-size $d mapping symbols in string sections; they go with the section.
            if machine == EM_AARCH64 and info >> 4 == 0 and cstr(body[strtab], nm_off).startswith(b"$"):
                continue
            if info >> 4 != 0 or size == 0:
                unsupported("unexpected symbol for a string")
            if piece_of[shndx][value] != value or piece_of[shndx][value + size - 1] != value:
                unsupported("symbol for something other than one string")

    def string_target(sec, sym, addend, from_sec):
        """The start of the string referred to. A section symbol has the offset in the addend; on
        x86-64 code references carry a RIP displacement in the addend, whereas AArch64 ADRP/LO12
        carry the direct offset in the addend."""
        value = syms[sym][4]
        if syms[sym][1] & 15 == STT_SECTION:
            if machine == EM_X86_64 and (secs[from_sec][FLAGS] & SHF_EXEC):
                unsupported("code refers to a string through its section")
            value = addend
        if not 0 <= value < len(piece_of[sec]):
            unsupported("reference to outside of %s" % names[sec].decode())
        return piece_of[sec][value]

    used, keep_whole = set(), set()
    for _, target, entries in relas:
        if target in piece_of:
            unsupported("relocations in a string section")
        for _, info, addend in entries:
            sec = syms[info >> 32][3]
            if sec in piece_of:
                start = string_target(sec, info >> 32, addend, target)
                used.add((sec, start))
                # The tables of trap locations refer to them by their own symbols.
                if secs[target][FLAGS] & SHF_EXEC or syms[info >> 32][1] & 15 == STT_SECTION:
                    keep_whole.add((sec, start))

    # Append the strings in use to .rodata.
    moved, places = {}, {}
    for sec, start in sorted(used):
        text = cstr(body[sec], start) + b"\0"
        if LOCATION.fullmatch(text) and (sec, start) not in keep_whole:
            text = text[len(LOCATION_DIR):]
        if text not in places:
            places[text] = len(body[rodata])
            body[rodata].extend(text)
        moved[sec, start] = places[text]

    # Rewrite the relocations. Symbols are old indices here, and sections as (section,).
    keeps_symbol = X86_KEEPS_SYMBOL if machine == EM_X86_64 else AARCH64_KEEPS_SYMBOL
    kept_syms = {k for k, y in enumerate(syms) if k > 0 and (y[1] >> 4 != 0 or y[3] >= 0xff00)}
    mapping_syms = set()
    if machine == EM_AARCH64:
        for k, y in enumerate(syms):
            if k > 0 and y[1] >> 4 == 0 and y[3] < 0xff00 and y[3] not in piece_of and y[3] not in addrsig_secs:
                if cstr(body[strtab], y[0]).startswith(b"$"):
                    mapping_syms.add(k)
    used_secs = set()
    for rela in relas:
        _, target, entries = rela
        left = []
        for offset, info, addend in entries:
            kind, sym = info & 0xffffffff, info >> 32
            _, sym_info, _, sec, value, _ = syms[sym]
            if sym in kept_syms or sec == 0 or kind in keeps_symbol:
                if sec in piece_of:
                    unsupported("relocation of type %d for a string" % kind)
                kept_syms.add(sym)
                left.append((offset, kind, sym, addend))
                continue
            if sym_info & 15 in (STT_TLS, STT_GNU_IFUNC):
                unsupported("relocation of type %d" % kind)
            if machine == EM_X86_64:
                if kind not in (R_X86_64_64, R_X86_64_PC32, R_X86_64_PLT32):
                    unsupported("relocation of type %d" % kind)
            else:
                if kind not in AARCH64_REWRITABLE:
                    unsupported("relocation of type %d" % kind)
                if sec in piece_of and kind in AARCH64_ALIGNED_LDST:
                    unsupported("aligned load/store relocation %d for a string" % kind)
            if sec in piece_of:
                start = string_target(sec, sym, addend, target)
                addend += value - start + moved[sec, start]
                sec = rodata
            else:
                addend += value
            if machine == EM_X86_64 and sec == target and kind != R_X86_64_64:
                disp = addend - offset
                if not -0x80000000 <= disp < 0x80000000:
                    unsupported("x86-64 pc32 displacement out of range")
                struct.pack_into("<i", body[target], offset, disp)
            elif machine == EM_AARCH64 and sec == target and kind == R_AARCH64_PREL32:
                disp = addend - offset
                if not -0x80000000 <= disp < 0x80000000:
                    unsupported("aarch64 prel32 displacement out of range")
                struct.pack_into("<i", body[target], offset, disp)
            elif machine == EM_AARCH64 and sec == target and kind in (R_AARCH64_JUMP26, R_AARCH64_CALL26):
                delta = addend - offset
                if offset & 3 or delta & 3:
                    unsupported("unaligned aarch64 branch relocation")
                disp = delta >> 2
                if not -(1 << 25) <= disp < (1 << 25):
                    unsupported("aarch64 branch displacement out of range")
                insn = struct.unpack_from("<I", body[target], offset)[0]
                expected_op = 0x94000000 if kind == R_AARCH64_CALL26 else 0x14000000
                if (insn & 0xfc000000) != expected_op or (insn & 0x03ffffff) != 0:
                    unsupported("unexpected instruction %#x for aarch64 branch" % insn)
                struct.pack_into("<I", body[target], offset, expected_op | (disp & 0x03ffffff))
            else:
                used_secs.add(sec)
                left.append((offset, kind, (sec,), addend))
        rela[2] = left

    kept_syms |= mapping_syms
    dropped = set(string_secs) | addrsig_secs | {r for r, _, left in relas if not left}
    new_sec, count = {}, 0
    for i in range(len(secs)):
        if i not in dropped:
            new_sec[i] = count
            count += 1

    # The new symbol table: sections, other local symbols without their names (except AArch64 $x/$d), then globals.
    new_strings, string_at = bytearray(b"\0"), {b"": 0}
    new_sym, new_syms = {0: 0}, [bytes(24)]
    for sec in sorted(used_secs):
        new_sym[(sec,)] = len(new_syms)
        new_syms.append(struct.pack("<IBBHQQ", 0, STT_SECTION, 0, new_sec[sec], 0, 0))
        secs[sec][FLAGS] &= ~SHF_MERGE  # or the next linker takes these addends for other constants
        if not secs[sec][FLAGS] & SHF_STRINGS:
            secs[sec][ENTSIZE] = 0
    first_global = None
    for k in sorted(kept_syms, key=lambda k: (syms[k][1] >> 4 != 0, k)):
        name, info, other, sec, value, size = syms[k]
        text = b""
        if info >> 4 != 0:
            first_global = first_global or len(new_syms)
            text = cstr(body[strtab], name)
        elif k in mapping_syms:
            text = cstr(body[strtab], name)
        if text not in string_at:
            string_at[text] = len(new_strings)
            new_strings += text + b"\0"
        new_sym[k] = len(new_syms)
        new_syms.append(struct.pack("<IBBHQQ", string_at[text], info, other, new_sec[sec] if sec < 0xff00 else sec, value, size))
    body[symtab] = b"".join(new_syms)
    body[strtab] = new_strings
    for r, _, left in relas:
        body[r] = b"".join(struct.pack("<QQq", offset, new_sym[sym] << 32 | kind, addend) for offset, kind, sym, addend in left)

    out = bytearray(header)
    table = bytearray()
    for i, s in enumerate(secs):
        if i in dropped:
            continue
        if i > 0:
            out.extend(bytes(-len(out) % max(s[ALIGN], 1)))
            s[OFFSET] = len(out)
        if s[TYPE] != SHT_NOBITS:
            s[SIZE] = len(body[i])
            out.extend(body[i])
        if s[TYPE] in (SHT_RELA, SHT_SYMTAB):
            s[LINK] = new_sec[s[LINK]]
            s[INFO] = new_sec[s[INFO]] if s[TYPE] == SHT_RELA else first_global or len(new_syms)
        elif s[LINK] or s[INFO]:
            unsupported("section %s with a link" % names[i].decode())
        table.extend(struct.pack("<IIQQQQIIQQ", *s))
    out.extend(bytes(-len(out) % 8))
    struct.pack_into("<Q", out, 40, len(out))
    struct.pack_into("<HH", out, 60, count, new_sec[shstrndx])
    out.extend(table)
    with open(out_path, "wb") as f:
        f.write(out)


main(sys.argv[1], sys.argv[2])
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

            # Once all code is in one section, no linker can leave out the functions that nothing uses.
            cur="$obj"
            roots=$(nm -g "$obj" 2>/dev/null | awk 'NF == 3 { printf " -u %s", $3 }')
            for tool in $linkers; do
                [ -n "$roots" ] || break
                # shellcheck disable=SC2086
                if command -v "$tool" >/dev/null 2>&1 &&
                    "$tool" -r --gc-sections $roots "$cur" -o "$tmp_dir/used.o" 2>/dev/null &&
                    [ "$(nm -g "$tmp_dir/used.o" 2>/dev/null | awk 'NF == 3 { print $3 }')" = \
                        "$(nm -g "$obj" | awk 'NF == 3 { print $3 }')" ]; then
                    cur="$tmp_dir/used.o"
                    break
                fi
                rm -f "$tmp_dir/used.o"
            done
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
            rm -f "$tmp_dir/used.o" "$tmp_dir/merged.o"

            for tool in $strippers; do
                if command -v "$tool" >/dev/null 2>&1; then
                    if "$tool" --strip-unneeded -R .llvm_addrsig "$dst" 2>/dev/null ||
                        "$tool" --strip-unneeded "$dst" 2>/dev/null; then
                        compacted=1
                        break
                    fi
                fi
            done

            command -v python3 >/dev/null 2>&1 || continue
            machine=$(od -An -tx1 -j18 -N2 "$dst" | tr -d ' \t\r\n')
            if [ "$machine" = 3e00 ] || [ "$machine" = b700 ]; then
                status=0
                reason=$(python3 -I "$tmp_dir/compact_elf.py" "$dst" "$tmp_dir/compact.o") || status=$?
                case $status in
                    0)
                        nm -g "$tmp_dir/compact.o" >/dev/null || die "compact_elf.py broke $member"
                        mv "$tmp_dir/compact.o" "$dst"
                        compacted=1
                        continue
                        ;;
                    3) echo "compact : $member: $reason; only trimming names" >&2 ;;
                    *) die "compact_elf.py failed on $member" ;;
                esac
            fi
            if python3 -I "$tmp_dir/trim_local_strtab.py" "$dst" "$tmp_dir/trimmed.o" 2>/dev/null &&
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
        # D leaves out times and owners. The ar of macOS does not know it.
        (cd "$tmp_dir/out" && { "$archiver" rcsD "$tmp_dir/out.a" "$@" 2>/dev/null ||
            "$archiver" rcs "$tmp_dir/out.a" "$@"; })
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
