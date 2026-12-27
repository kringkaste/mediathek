#!/usr/bin/env bash
# Builds a fully statically linked release binary (static glibc, crt-static).
# Run inside nix-shell. Result: dist/mediathek
set -euo pipefail
cd "$(dirname "$0")/.."
TARGET=x86_64-unknown-linux-gnu
# --target keeps RUSTFLAGS from applying to build scripts and proc macros
: "${GLIBC_STATIC_LIB:?please run inside nix-shell}"
RUSTFLAGS="-C target-feature=+crt-static -L native=$GLIBC_STATIC_LIB" cargo build --release --target "$TARGET"
mkdir -p dist
cp "target/$TARGET/release/mediathek" dist/mediathek
strip dist/mediathek
file dist/mediathek
