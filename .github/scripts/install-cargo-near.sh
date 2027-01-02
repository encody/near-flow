#!/usr/bin/env bash
# Installs the cargo-near that CI builds contracts with. Its version decides the
# Wasm's bytes, and so the code sizes the gas lockfiles record. The release's
# binary, checked against its pinned SHA-256.
set -euo pipefail
cd "$(mktemp -d)"
curl --proto '=https' --tlsv1.2 -LsSfo cargo-near.tar.gz \
  https://github.com/near/cargo-near/releases/download/cargo-near-v0.24.0/cargo-near-x86_64-unknown-linux-gnu.tar.gz
echo "8bd30cf2fa2ff035351808163ffcd6a918b1c7c790b8aba2b7d4ae590b080cc7  cargo-near.tar.gz" | sha256sum -c --quiet
tar -xzf cargo-near.tar.gz --strip-components=1 -C ~/.cargo/bin cargo-near-x86_64-unknown-linux-gnu/cargo-near
cargo near --version
