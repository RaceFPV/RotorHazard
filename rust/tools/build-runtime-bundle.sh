#!/bin/bash
# Build the embedded Python runtime bundle for one target.
#
# Downloads a pinned python-build-standalone CPython (install_only_stripped),
# installs the plugin bridge's Python dependencies into it, and repacks
# `python/` as a tar.gz that rust/server/build.rs embeds into the binary.
# Nothing from the target interpreter is executed: wheels are downloaded for
# the target platform, so this runs on an x86_64 Linux runner for every target.
#
# Usage: rust/tools/build-runtime-bundle.sh <target-triple> <pip-platform-tag>
#   target triple      x86_64-unknown-linux-gnu | aarch64-unknown-linux-gnu |
#                      x86_64-pc-windows-msvc   | aarch64-apple-darwin
#   pip platform tag   manylinux2014_x86_64 | manylinux2014_aarch64 |
#                      win_amd64 | macosx_11_0_arm64
# Output: rust/server/runtime/<target-triple>.tar.gz
set -euo pipefail

TARGET="${1:?target triple}"
PLATFORM="${2:?pip platform tag}"

# Pinned on purpose: a new Python version is a release-notes line and a
# checksum bump here, not a silent drift.
PBS_RELEASE=20261215
PY_VERSION=3.12.16

case "$TARGET" in
    x86_64-unknown-linux-gnu)  SHA256=482ab7e324d42b0701f9ae88a8a86e9591b84a9a89d69e91d760796474609aad ;;
    aarch64-unknown-linux-gnu) SHA256=377068f63325422b75679c9c1b3f9a73d5630ea545b289cfe4bc6b969dfd1c20 ;;
    x86_64-pc-windows-msvc)    SHA256=51ce1061f62891598a63d3adefd55d4e6381ac82f2d2dbc7fe352511789831da ;;
    aarch64-apple-darwin)      SHA256=608715a9847420a9928bdf8d2fb8138b85fdd688880a5f957c25513160597255 ;;
    *) echo "no pinned Python runtime for target '$TARGET'"; exit 1 ;;
esac

URL="https://github.com/astral-sh/python-build-standalone/releases/download/${PBS_RELEASE}/cpython-${PY_VERSION}+${PBS_RELEASE}-${TARGET}-install_only_stripped.tar.gz"

cd "$(dirname "$0")/../.."   # repo root
OUT_DIR="${RH_RUNTIME_OUT_DIR:-rust/server/runtime}"
mkdir -p "$OUT_DIR"

WORK=$(mktemp -d)
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT

echo "== fetching $URL"
curl -fsSL --retry 3 -o "$WORK/python.tar.gz" "$URL"
echo "${SHA256}  $WORK/python.tar.gz" | sha256sum -c -
tar -xzf "$WORK/python.tar.gz" -C "$WORK"

# install_only archives are already rooted at python/.
if [ "$TARGET" = "x86_64-pc-windows-msvc" ]; then
    SITE="$WORK/python/Lib/site-packages"
else
    SITE="$WORK/python/lib/python3.12/site-packages"
fi
mkdir -p "$SITE"

# What rhapi_bridge.py needs: the socketio client, its two transports (requests
# for long-polling, websocket-client for websocket) and their dependencies.
# Pins match src/server/requirements.txt where it has them.
echo "== installing bridge dependencies into $SITE"
python3 -m pip install --quiet --disable-pip-version-check --no-compile \
    --target "$SITE" \
    --platform "$PLATFORM" --python-version 3.12 --implementation cp --abi cp312 \
    --only-binary=:all: \
    'python-socketio==5.16.*' 'python-engineio==4.13.*' \
    'websocket-client==1.9.*' 'requests==2.34.*'

# Sanity: the bridge does `import socketio`; the package must be in the tree.
test -d "$SITE/socketio" || { echo "socketio missing from $SITE"; exit 1; }
test -d "$SITE/engineio" || { echo "engineio missing from $SITE"; exit 1; }
test -d "$SITE/requests" || { echo "requests missing from $SITE"; exit 1; }
test -d "$SITE/websocket" || { echo "websocket-client missing from $SITE"; exit 1; }

mkdir -p "$OUT_DIR"
OUT="$OUT_DIR/${TARGET}.tar.gz"
echo "== packing $OUT"
tar -C "$WORK" -czf "$OUT" python
ls -l "$OUT"
du -h "$OUT" | cut -f1
