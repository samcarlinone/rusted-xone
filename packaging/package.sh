#!/bin/bash
# Builds the release archive for users: dist/rusted-xone-VERSION.tar.gz
set -euo pipefail
cd "$(dirname "$0")/.."
target=x86_64-unknown-linux-musl
cargo fmt --check
cargo clippy --locked --all-targets --features sim -- -D warnings
cargo build --release --locked --target $target
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
name=rusted-xone-$version
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/$name" dist
cp target/$target/release/rusted-xone README.md LICENSE packaging/{install.sh,uninstall.sh,*.service,*.rules,*.conf} "$work/$name/"
tar -C "$work" --owner=0 --group=0 -czf "dist/$name.tar.gz" "$name"
echo "dist/$name.tar.gz"
