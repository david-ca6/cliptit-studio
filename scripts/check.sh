#!/usr/bin/env sh
set -eu
cargo fmt --all --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
python3 -m unittest discover -s helpers -p 'test_*.py'
cargo build --workspace
python3 scripts/smoke_api.py
