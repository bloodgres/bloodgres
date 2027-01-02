#!/usr/bin/env bash
# Package an already built bloodgres CLI binary for GitHub Releases.
#
#   scripts/package-cli.sh TARGET [BIN_PATH]
#
# BIN_PATH defaults to target/release/bloodgres when TARGET is the host, else
# target/TARGET/release/bloodgres (bloodgres.exe for Windows).
# Writes under target/prebuilt:
#   bloodgres-cli-TARGET-VERSION/                (bin/, SHA256SUMS.txt, LICENSE if present)
#   bloodgres-cli-TARGET-VERSION.tar.gz
#   bloodgres-cli-TARGET-VERSION.tar.gz.sha256
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

die() {
    echo "package-cli: error: $*" >&2
    exit 1
}

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$@"
    else
        shasum -a 256 "$@"
    fi
}

[ $# -ge 1 ] && [ $# -le 2 ] || die "usage: package-cli.sh TARGET [BIN_PATH]"
TARGET=$1

case "$TARGET" in
    x86_64-unknown-linux-gnu | aarch64-unknown-linux-gnu | \
        x86_64-unknown-linux-musl | aarch64-unknown-linux-musl | \
        aarch64-apple-darwin | x86_64-apple-darwin | x86_64-pc-windows-msvc) ;;
    *) die "unsupported target: $TARGET" ;;
esac

case "$TARGET" in
    *-windows-*) EXE=bloodgres.exe ;;
    *) EXE=bloodgres ;;
esac

host=$(rustc -vV | awk '/^host: / { print $2 }')
if [ $# -eq 2 ]; then
    BIN_PATH=$2
elif [ "$TARGET" = "$host" ]; then
    BIN_PATH="$ROOT/target/release/$EXE"
else
    BIN_PATH="$ROOT/target/$TARGET/release/$EXE"
fi
[ -f "$BIN_PATH" ] || die "no binary $BIN_PATH (build it, or pass BIN_PATH)"
# A bare or relative path must not be looked up in PATH or lost by a later cd.
BIN_PATH="$(cd "$(dirname "$BIN_PATH")" && pwd)/$(basename "$BIN_PATH")"

# Reject a binary built for another CPU where the host tools can tell.
case "$TARGET" in
    x86_64-unknown-linux-*) machine="X86-64" ;;
    aarch64-unknown-linux-*) machine="AArch64" ;;
    *) machine="" ;;
esac
if [ -n "$machine" ] && command -v readelf >/dev/null 2>&1; then
    headers=$(readelf -h "$BIN_PATH") || die "readelf cannot read $BIN_PATH"
    printf '%s\n' "$headers" | grep "Machine:.*$machine" >/dev/null ||
        die "$BIN_PATH is not a $machine binary"
fi
# The musl binary is for systems with any glibc or none, so it must not need a loader or a library.
case "$TARGET" in
    *-linux-musl)
        command -v readelf >/dev/null 2>&1 || die "readelf is needed to check that $BIN_PATH is static"
        dynamic=$(readelf -l -d "$BIN_PATH" | grep -E 'INTERP|\(NEEDED\)' || true)
        [ -z "$dynamic" ] || die "$BIN_PATH is not static: $dynamic"
        echo "static  : no interpreter and no shared libraries"
        ;;
esac
# A static binary runs on a glibc host of the same CPU too.
if [ "$TARGET" = "$host" ] || [ "$TARGET" = "${host%-gnu}-musl" ]; then
    "$BIN_PATH" --version || die "$BIN_PATH --version failed"
fi

VERSION=$(awk -F'"' '/^\[/ { section = $0 } section == "[workspace.package]" && /^version *=/ { print $2 }' "$ROOT/Cargo.toml")
[ -n "$VERSION" ] || die "no workspace.package version in Cargo.toml"

NAME="bloodgres-cli-$TARGET-$VERSION"
OUT_ROOT="$ROOT/target/prebuilt"
OUT="$OUT_ROOT/$NAME"
rm -rf "$OUT"
mkdir -p "$OUT/bin"
cp "$BIN_PATH" "$OUT/bin/$EXE"
chmod 755 "$OUT/bin/$EXE"
if [ -f "$ROOT/LICENSE" ]; then
    cp "$ROOT/LICENSE" "$OUT/LICENSE"
fi

(
    cd "$OUT"
    sha256 "bin/$EXE" >SHA256SUMS.txt
    sha256 -c SHA256SUMS.txt
)

COPYFILE_DISABLE=1 tar -czf "$OUT_ROOT/$NAME.tar.gz" -C "$OUT_ROOT" "$NAME"
(
    cd "$OUT_ROOT"
    sha256 "$NAME.tar.gz" >"$NAME.tar.gz.sha256"
    sha256 -c "$NAME.tar.gz.sha256"
)
echo "package : $OUT_ROOT/$NAME.tar.gz"
