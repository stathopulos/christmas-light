#!/bin/sh
set -eu

if [ "$#" -ne 1 ] || [ -z "$1" ]; then
    echo "usage: $0 <iPhone simulator UDID>" >&2
    exit 2
fi

cd "$(dirname "$0")/../.."
cargo xtask ios

# Xcode picks the adjacent app project over Package.swift. Expose just the
# package, keeping the relative path from FormatTests to the shared fixtures.
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
mkdir -p "$work/apps/ios"
ln -s "$PWD/crates" "$work/crates"
for item in Package.swift Sources Tests Frameworks; do
    ln -s "$PWD/apps/ios/$item" "$work/apps/ios/"
done

cd "$work/apps/ios"
xcodebuild test -scheme BulbKit -destination "platform=iOS Simulator,id=$1" \
    -parallel-testing-enabled NO -derivedDataPath "$work/DerivedData" \
    COMPILER_INDEX_STORE_ENABLE=NO
