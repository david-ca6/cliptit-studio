#!/usr/bin/env sh
set -eu
cargo fmt --all --check
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
python3 -m unittest discover -s helpers -p 'test_*.py'
cargo build --locked --workspace
python3 scripts/smoke_api.py
