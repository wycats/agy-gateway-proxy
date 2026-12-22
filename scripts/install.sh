#!/bin/sh
# Test, lint, build release binaries, and install via agy-gateway-ctl.
set -eu

REPO_DIR="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
TARGET_DIR="$(cargo metadata --manifest-path "$REPO_DIR/Cargo.toml" --format-version 1 --no-deps | python3 -c 'import sys, json; print(json.load(sys.stdin)["target_directory"])')"

cd "$REPO_DIR"
sh -n "$REPO_DIR/scripts/env/agy-gateway-env.sh" "$REPO_DIR/scripts/env/agy-personal-env.sh"
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release --workspace

exec "$TARGET_DIR/release/agy-gateway-ctl" install \
  --proxy-bin "$TARGET_DIR/release/agy-gateway-proxy" \
  --no-relaunch
