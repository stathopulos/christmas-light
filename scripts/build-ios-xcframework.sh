#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

TARGETS=(
    "aarch64-apple-ios"
    "aarch64-apple-ios-sim"
    "aarch64-apple-darwin"
)

HEADERS_DIR="$REPO_ROOT/crates/bulb-ffi/include"
OUT_DIR="$REPO_ROOT/apps/ios/Frameworks"
XCFRAMEWORK_PATH="$OUT_DIR/BulbFFI.xcframework"

for target in "${TARGETS[@]}"; do
    echo "==> Building bulb-ffi (release) for ${target}..."
    cargo build -p bulb-ffi --release --target "${target}"
done

mkdir -p "$OUT_DIR"
rm -rf "$XCFRAMEWORK_PATH"

echo "==> Creating ${XCFRAMEWORK_PATH}..."
xcodebuild -create-xcframework \
    -library "$REPO_ROOT/target/aarch64-apple-ios/release/libbulb_ffi.a" \
    -headers "$HEADERS_DIR" \
    -library "$REPO_ROOT/target/aarch64-apple-ios-sim/release/libbulb_ffi.a" \
    -headers "$HEADERS_DIR" \
    -library "$REPO_ROOT/target/aarch64-apple-darwin/release/libbulb_ffi.a" \
    -headers "$HEADERS_DIR" \
    -output "$XCFRAMEWORK_PATH"

echo "==> Successfully generated ${XCFRAMEWORK_PATH}"
