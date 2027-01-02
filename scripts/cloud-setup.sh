#!/usr/bin/env bash
# Prepare a fresh Linux x86-64 machine, such as a Claude Code cloud session, to build and test Bloodgres:
# the pinned Blood toolchain, stable Rust and the PostgreSQL 18 image that the oracle tests start.
# Safe to run again. Versions and checksums come from .github/workflows/ci.yml.
set -euo pipefail
cd "$(dirname "$0")/.."

ci=.github/workflows/ci.yml
value() { sed -n "s/^  $1: *\"\{0,1\}\([^\"]*\)\"\{0,1\}\$/\1/p" "$ci" | head -n 1; }
version=$(value BLOOD_VERSION)
sha256=$(value BLOOD_SHA256_LINUX_X86_64)
image=$(value PG18_IMAGE)
[ -n "$version" ] && [ -n "$sha256" ] && [ -n "$image" ] || { echo "cannot read the pins in $ci" >&2; exit 1; }
[ "$(uname -s)-$(uname -m)" = Linux-x86_64 ] || { echo "only Linux x86-64 is supported" >&2; exit 1; }

as_root() { if [ "$(id -u)" = 0 ]; then "$@"; else sudo -n "$@"; fi; }

toolchain="$HOME/.blood/toolchains/v$version"
if ! "$toolchain/blood" --version >/dev/null 2>&1; then
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    archive="blood-$version-linux-x86_64.tar.gz"
    curl -fsSL --retry 3 -o "$tmp/$archive" \
        "https://github.com/anomalyco/blood/releases/download/v$version/$archive"
    echo "$sha256  $tmp/$archive" | sha256sum -c -
    mkdir -p "$toolchain"
    tar -xzf "$tmp/$archive" -C "$toolchain"
fi
mkdir -p "$HOME/.blood/bin"
ln -sfn "$toolchain/blood" "$HOME/.blood/bin/blood"
as_root ln -sfn "$toolchain/blood" /usr/local/bin/blood || echo "add $HOME/.blood/bin to PATH" >&2
"$toolchain/blood" --version

if command -v rustup >/dev/null 2>&1; then
    rustup toolchain install stable --profile minimal --component clippy
    rustup default stable
fi
cargo --version

# Without this image the PostgreSQL 18 tests pass without testing anything, so its absence is an error.
if ! docker info >/dev/null 2>&1; then
    as_root sh -c 'nohup dockerd >/tmp/dockerd.log 2>&1 &'
    for _ in $(seq 30); do docker info >/dev/null 2>&1 && break; sleep 1; done
fi
docker pull --quiet "$image"
docker tag "$image" pgvector/pgvector:pg18
docker run --rm pgvector/pgvector:pg18 postgres --version | grep -F '(PostgreSQL) 18.'
echo "ready"
