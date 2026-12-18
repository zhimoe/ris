#!/usr/bin/env bash
# Cross-compile the Ris CLI to a Windows x86-64 executable using Zig.
#
# Requirements:
#   - zig on PATH (tested with Zig 0.17.1)
#   - cargo-zigbuild: cargo install cargo-zigbuild --locked
#   - Rust target x86_64-pc-windows-gnu: rustup target add x86_64-pc-windows-gnu
#
# The GNU target is used because Zig ships MinGW headers/libs; the MSVC target
# additionally needs the Windows SDK (e.g. via cargo-xwin) to build aws-lc-sys.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

TARGET="x86_64-pc-windows-gnu"
DEBUG=0

usage() {
    cat <<'USAGE'
Usage: scripts/build-windows.sh [--release|--debug]

Cross-compile crates/ris-cli to a Windows x86-64 PE executable via Zig.

Options:
  --release   Optimized build (default) -> target/x86_64-pc-windows-gnu/release/ris.exe
  --debug     Debug build               -> target/x86_64-pc-windows-gnu/debug/ris.exe
  -h, --help  Show this help

Environment:
  RIS_WIN_TARGET   Rust target override; must contain "windows-gnu" or "windows-gnullvm"
USAGE
}

while [ $# -gt 0 ]; do
    case "$1" in
        --release)
            DEBUG=0
            shift
            ;;
        --debug)
            DEBUG=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

TARGET="${RIS_WIN_TARGET:-$TARGET}"
case "$TARGET" in
    *windows-gnu*|*windows-gnullvm*) ;;
    *)
        echo "error: target '$TARGET' is not supported by this Zig script." >&2
        echo "       use x86_64-pc-windows-gnu (Zig ships MinGW headers/libs)." >&2
        echo "       The MSVC target needs Windows SDK headers (e.g. cargo-xwin) for aws-lc-sys." >&2
        exit 2
        ;;
esac

if ! command -v zig >/dev/null 2>&1; then
    echo "error: zig not found on PATH. Install Zig (>= 0.14; tested with 0.17.1)." >&2
    exit 1
fi
if ! command -v cargo >/dev/null 2>&1; then
    echo "error: cargo not found on PATH." >&2
    exit 1
fi
if ! command -v cargo-zigbuild >/dev/null 2>&1; then
    echo "error: cargo-zigbuild not found." >&2
    echo "       install it with: cargo install cargo-zigbuild --locked" >&2
    exit 1
fi
if command -v rustup >/dev/null 2>&1; then
    if ! rustup target list --installed 2>/dev/null | grep -qx "$TARGET"; then
        echo "error: Rust target '$TARGET' is not installed." >&2
        echo "       install it with: rustup target add $TARGET" >&2
        exit 1
    fi
fi

if [ "$DEBUG" -eq 1 ]; then
    PROFILE_DIR="debug"
    cargo zigbuild -p ris-cli --target "$TARGET"
else
    PROFILE_DIR="release"
    cargo zigbuild --release -p ris-cli --target "$TARGET"
fi

OUT="target/$TARGET/$PROFILE_DIR/ris.exe"
if [ ! -f "$OUT" ]; then
    echo "error: expected output not found: $OUT" >&2
    exit 1
fi

# Verify the DOS/PE magic ("MZ") so a failed/mis-targeted build is caught.
MAGIC="$(od -An -tx1 -N2 "$OUT" | tr -d ' \n')"
if [ "$MAGIC" != "4d5a" ]; then
    echo "error: $OUT is not a PE executable (magic=$MAGIC)" >&2
    exit 1
fi

SIZE="$(wc -c < "$OUT" | tr -d ' ')"
if command -v file >/dev/null 2>&1; then
    file "$OUT"
fi
echo "Built Windows executable: $OUT ($SIZE bytes)"
