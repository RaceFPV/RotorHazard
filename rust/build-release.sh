#!/bin/bash
# Builds release binaries into dist/ as plain executables — no archives.
#   dist/rh-server-linux-x86_64
#   dist/rh-server-linux-aarch64
# The artifact is named after the *host* architecture, so this script gives
# the right binary whether it runs on an x86_64 GitHub-hosted runner or
# natively on an aarch64 box (the Pi 5 self-hosted runner). A cross build of
# the other Linux architecture is attempted only when that rustup target
# happens to be installed.
# The binary embeds all assets (static, templates, language.json) and
# resolves its own data directory (RH_DATA_DIR env, datapath.ini,
# exe-dir data/, ~/rh-data), so a single file is the whole install.
#
# Usage: ./rust/build-release.sh
set -eu

cd "$(dirname "$0")/.."   # repo root

HOST_TRIPLE=$(rustc -vV | sed -n 's/^host: //p')
case "$HOST_TRIPLE" in
    x86_64-*)  HOST_ARCH=x86_64 ;;
    aarch64-*) HOST_ARCH=aarch64 ;;
    *)         HOST_ARCH=$(uname -m) ;;
esac

# Linuxbrew's pkg-config (if on PATH) shadows the system one but does not
# know the Debian/Ubuntu system .pc directories; make sure the host ones are
# searched. The multiarch directory differs per architecture
# (x86_64-linux-gnu vs aarch64-linux-gnu), so derive it instead of hardcoding.
MULTIARCH=$(cc -dumpmachine 2>/dev/null || true)
if [ -n "$MULTIARCH" ] && [ -d "/usr/lib/$MULTIARCH/pkgconfig" ]; then
    export PKG_CONFIG_PATH="/usr/lib/$MULTIARCH/pkgconfig:/usr/share/pkgconfig${PKG_CONFIG_PATH:+:${PKG_CONFIG_PATH}}"
fi

mkdir -p dist

echo "== building ${HOST_ARCH} release binary (host ${HOST_TRIPLE}) =="
cargo build --release --manifest-path rust/server/Cargo.toml
cp rust/target/release/rh-server "dist/rh-server-linux-${HOST_ARCH}"
echo "Built: dist/rh-server-linux-${HOST_ARCH}"

# Cross build of the other Linux architecture, only when its target is
# installed. On an aarch64 host the aarch64 target *is* the host, so this is
# skipped there and nothing is built twice.
if [ "$HOST_ARCH" != "aarch64" ] && rustup target list --installed 2>/dev/null | grep -qx 'aarch64-unknown-linux-gnu'; then
    echo "== cross-building aarch64 (Raspberry Pi) binary =="
    cargo build --release --manifest-path rust/server/Cargo.toml --target aarch64-unknown-linux-gnu
    cp rust/target/aarch64-unknown-linux-gnu/release/rh-server dist/rh-server-linux-aarch64
    echo "Built: dist/rh-server-linux-aarch64"
fi
