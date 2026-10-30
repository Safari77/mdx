#!/bin/sh

# RUSTSEC-2024-0436 paste: rust_icu
cargo audit && cargo clippy && cargo build --release && \
  cargo release patch --no-publish --execute
