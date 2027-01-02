#!/usr/bin/env bash
# Moves starter/ to near-flow <version> and profiles it again with the matching
# cargo-near-flow: a new near-flow can change gas, step layouts and code size.
# Needs the cargo-near CI pins (install-cargo-near.sh) on PATH.
set -euo pipefail
version=$1
cd "$(dirname "$0")/../../starter"
cargo add --quiet "near-flow@${version%.*}"
cargo add --quiet --dev "near-flow@${version%.*}" "near-flow-profile@${version%.*}"
cargo update --quiet -p near-flow -p near-flow-profile
locked=$(cargo metadata --format-version 1 --locked | jq -r '.packages[] | select(.name == "near-flow") | .version')
[[ $locked == "$version" ]] || { echo "near-flow resolved to $locked, not $version" >&2; exit 1; }
cargo install --quiet --locked "cargo-near-flow@$version"
cargo near-flow profile
