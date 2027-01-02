#!/usr/bin/env bash
# Builds each published library's docs the way docs.rs does: from its packaged
# .crate, outside the workspace, with a lockfile made from its own manifest,
# and with nightly and only its `[package.metadata.docs.rs]` features.
#
# docs.rs fetches that lockfile and then builds offline. A package that a
# feature reaches only through those settings, and not through `[features]`,
# is then missing, and docs.rs fails (#123). So this does the same, in a fresh
# cargo home for each crate: an offline build can otherwise still find the
# package in an index that an earlier build cached.
#
# Crates that depend on near-sdk have a `__native` feature, not for users, for
# this: near-sdk refuses a build outside Wasm unless one of its own features is
# on, and docs.rs, cargo-semver-checks and `cargo publish`'s verification all
# build outside Wasm.
#
# The packages of this workspace stand in for crates.io's through
# `[patch.crates-io]`, so versions not published yet resolve too.
set -euo pipefail

export CARGO_TARGET_DIR="$PWD/target/docs-rs"
# Outside the repository, or cargo would take the packages for members of its
# workspace.
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

cargo package --workspace --no-verify --allow-dirty --quiet
packages=$(cargo metadata --no-deps --format-version 1 | jq -c '[.packages[] | select(.publish != [])]')

patches=()
while read -r name version; do
  tar xzf "$CARGO_TARGET_DIR/package/$name-$version.crate" -C "$work"
  patches+=(--config "patch.crates-io.$name.path='$work/$name-$version'")
done < <(jq -r '.[] | "\(.name) \(.version)"' <<<"$packages")

jq -r '.[] | select(any(.targets[].kind[]; . == "lib" or . == "proc-macro"))
  | "\(.name) \(.version) \(.metadata.docs.rs.features // [] | join(","))"' <<<"$packages" |
while read -r name version features; do
  echo "::group::$name [$features]"
  cd "$work/$name-$version"
  export CARGO_HOME="$work/cargo-home-$name" RUSTDOCFLAGS="--cfg docsrs -D warnings"
  cargo generate-lockfile --quiet "${patches[@]}"
  cargo fetch --quiet "${patches[@]}"
  cargo +nightly rustdoc --lib --offline ${features:+--features "$features"} \
    -Zrustdoc-map "${patches[@]}" </dev/null
  echo "::endgroup::"
done
