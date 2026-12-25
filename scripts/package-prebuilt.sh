#!/usr/bin/env bash
# Package an already built native library as the platform crate bloodgres-lib-<target>.
#
#   scripts/package-prebuilt.sh TARGET [LIB_DIR]
#
# LIB_DIR defaults to blood/target when TARGET is the host, else blood/target/TARGET.
# Writes under target/prebuilt:
#   bloodgres-lib-TARGET/                   the crate (lib/, include/, SHA256SUMS.txt)
#   bloodgres-lib-TARGET-VERSION.crate      what `cargo publish` would upload
#   bloodgres-lib-TARGET-VERSION.tar.gz     the same crate directory, for GitHub Releases
set -euo pipefail

MAX_PACKAGE_BYTES=$((10 * 1024 * 1024))
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

die() {
    echo "package-prebuilt: error: $*" >&2
    exit 1
}

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$@"
    else
        shasum -a 256 "$@"
    fi
}

[ $# -ge 1 ] && [ $# -le 2 ] || die "usage: package-prebuilt.sh TARGET [LIB_DIR]"
TARGET=$1

case "$TARGET" in
    x86_64-unknown-linux-gnu | aarch64-unknown-linux-gnu | \
        x86_64-unknown-linux-musl | aarch64-unknown-linux-musl | \
        aarch64-apple-darwin | x86_64-apple-darwin | x86_64-pc-windows-msvc) ;;
    *) die "unsupported target: $TARGET" ;;
esac

if [ $# -eq 2 ]; then
    LIB_DIR=$2
else
    host=$(rustc -vV | awk '/^host: / { print $2 }')
    # Never label the host's library with another target's name.
    if [ "$TARGET" = "$host" ]; then
        LIB_DIR="$ROOT/blood/target"
    else
        LIB_DIR="$ROOT/blood/target/$TARGET"
    fi
fi
[ -d "$LIB_DIR" ] || die "no library directory $LIB_DIR (build it, or pass LIB_DIR)"

LIBS=()
case "$TARGET" in
    x86_64-pc-windows-msvc)
        [ -f "$LIB_DIR/bloodgres.dll" ] || die "no bloodgres.dll in $LIB_DIR"
        LIBS+=(bloodgres.dll)
        if [ -f "$LIB_DIR/bloodgres.dll.lib" ]; then
            LIBS+=(bloodgres.dll.lib)
        elif [ -f "$LIB_DIR/bloodgres.lib" ]; then
            LIBS+=(bloodgres.lib)
        else
            die "no import library (bloodgres.dll.lib or bloodgres.lib) in $LIB_DIR"
        fi
        ;;
    x86_64-apple-darwin)
        if [ -f "$LIB_DIR/libbloodgres.a" ]; then
            LIBS+=(libbloodgres.a)
        else
            LIBS+=(libbloodgres.dylib)
        fi
        ;;
    *) LIBS+=(libbloodgres.a) ;;
esac
for lib in "${LIBS[@]}"; do
    [ -f "$LIB_DIR/$lib" ] || die "no $lib in $LIB_DIR"
done

# Reject a library built for another CPU where the host tools can tell.
case "$TARGET" in
    x86_64-unknown-linux-*) machine="X86-64" ;;
    aarch64-unknown-linux-*) machine="AArch64" ;;
    *) machine="" ;;
esac
if [ -n "$machine" ] && command -v readelf >/dev/null 2>&1; then
    headers=$(readelf -h "$LIB_DIR/libbloodgres.a") || die "readelf cannot read the archive"
    printf '%s\n' "$headers" | grep "Machine:.*$machine" >/dev/null ||
        die "$LIB_DIR/libbloodgres.a is not a $machine library"
fi

# Symbol hygiene and size. Binutils cannot read a Windows DLL's exports the same way.
case "$TARGET" in
    x86_64-pc-windows-msvc) echo "note    : symbol check skipped for the Windows DLL" ;;
    *) "$ROOT/scripts/build-native.sh" --check-archive "$LIB_DIR/${LIBS[0]}" ;;
esac

HEADER="$LIB_DIR/include/bloodgres.h"
[ -f "$HEADER" ] || HEADER="$ROOT/blood/target/include/bloodgres.h"
[ -f "$HEADER" ] || die "bloodgres.h not found; build with --emit-header first"

VERSION=$(awk -F'"' '/^\[/ { section = $0 } section == "[workspace.package]" && /^version *=/ { print $2 }' "$ROOT/Cargo.toml")
[ -n "$VERSION" ] || die "no workspace.package version in Cargo.toml"

NAME="bloodgres-lib-$TARGET"
OUT_ROOT="$ROOT/target/prebuilt"
OUT="$OUT_ROOT/$NAME"
rm -rf "$OUT"
mkdir -p "$OUT/lib" "$OUT/include" "$OUT/src"
for lib in "${LIBS[@]}"; do
    cp "$LIB_DIR/$lib" "$OUT/lib/$lib"
done
cp "$HEADER" "$OUT/include/bloodgres.h"

# `links` must differ per target: Cargo resolves all platform dependencies together and rejects
# two packages with the same value. The empty [workspace] keeps the crate, which sits under the
# repository's target/, out of the root workspace.
cat >"$OUT/Cargo.toml" <<EOF
[package]
name = "$NAME"
version = "$VERSION"
edition = "2024"
rust-version = "1.85"
license = "MIT"
description = "Prebuilt Bloodgres native library for $TARGET"
repository = "https://github.com/luisfelipeluis49/bloodgres"
readme = "README.md"
links = "bloodgres_prebuilt_${TARGET//-/_}"
build = "build.rs"
include = ["/Cargo.toml", "/README.md", "/SHA256SUMS.txt", "/build.rs", "/src/**", "/lib/**", "/include/**"]

[workspace]
EOF

cat >"$OUT/build.rs" <<'EOF'
//! Tells `bloodgres-sys` where the library is. Linking is left to that crate.

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("Cargo did not set CARGO_MANIFEST_DIR");
    let lib_dir = std::path::Path::new(&dir).join("lib");
    println!("cargo::rerun-if-changed=lib");
    println!("cargo::metadata=lib_dir={}", lib_dir.display());
}
EOF

cat >"$OUT/src/lib.rs" <<EOF
//! Prebuilt Bloodgres native library for \`$TARGET\`. It has no Rust API: \`bloodgres-sys\` links it.
EOF

cat >"$OUT/README.md" <<EOF
# $NAME

The prebuilt [Bloodgres](https://github.com/luisfelipeluis49/bloodgres) native library for
\`$TARGET\`. Unpack this package and set \`BLOODGRES_PREBUILT_DIR\` to its absolute path.
Check the files with \`sha256sum -c SHA256SUMS.txt\`.
EOF

(
    cd "$OUT"
    sha256 lib/* include/* >SHA256SUMS.txt
    sha256 -c SHA256SUMS.txt
)

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
# The verify step compiles the packaged crate, so a broken skeleton fails here.
cargo package --manifest-path "$OUT/Cargo.toml" --target-dir "$tmp" --allow-dirty --offline
rm -f "$OUT/Cargo.lock"
crate="$tmp/package/$NAME-$VERSION.crate"
listing=$(tar -tzf "$crate")
for file in "${LIBS[@]/#/lib/}" include/bloodgres.h SHA256SUMS.txt; do
    printf '%s\n' "$listing" | grep -x -F "$NAME-$VERSION/$file" >/dev/null ||
        die "$file is missing from the .crate"
done

cp "$crate" "$OUT_ROOT/"
tarball="$OUT_ROOT/$NAME-$VERSION.tar.gz"
COPYFILE_DISABLE=1 tar -czf "$tarball" -C "$OUT_ROOT" "$NAME"
for package in "$OUT_ROOT/$NAME-$VERSION.crate" "$tarball"; do
    bytes=$(wc -c <"$package" | tr -d ' ')
    [ "$bytes" -lt "$MAX_PACKAGE_BYTES" ] ||
        die "$package is $bytes bytes; the limit is $MAX_PACKAGE_BYTES"
    echo "package : $package ($bytes bytes, limit $MAX_PACKAGE_BYTES)"
done
echo "crate   : $OUT"
