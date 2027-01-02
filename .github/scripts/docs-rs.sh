#!/usr/bin/env bash
# Builds each published library's docs the way docs.rs does: from its packaged
# .crate, outside the workspace, with a lockfile made from its own manifest,
# and with nightly and only its `[package.metadata.docs.rs]` features.
#
# docs.rs fetches that lockfile and then builds offline. A package that a
# feature reaches only through those settings, and not through `[features]`,
# is then missing, and docs.rs fails (#123). So this does the same, in a cargo
# home for each crate: an offline build can otherwise still find the package
# in an index that an earlier build cached.
#
# The packages of this workspace stand in for crates.io's through
# `[patch.crates-io]`, so versions not published yet resolve too.
set -euo pipefail

root=$(pwd)
export CARGO_TARGET_DIR="$root/target/docs-rs"
# Outside the repository, or cargo would take the packages for members of its
# workspace. Emptied on every run, so each cargo home starts fresh.
work="${TMPDIR:-/tmp}/near-flow-docs-rs"
rm -rf "$work"
mkdir -p "$work"

cargo package --workspace --no-verify --allow-dirty --quiet
packages=$(cargo metadata --no-deps --format-version 1 | jq -c '[.packages[] | select(.publish != [])]')

patches=()
for row in $(jq -r '.[] | "\(.name)@\(.version)"' <<<"$packages"); do
  name=${row%@*} version=${row#*@}
  tar xzf "$CARGO_TARGET_DIR/package/$name-$version.crate" -C "$work"
  patches+=(--config "patch.crates-io.$name.path='$work/$name-$version'")
done

jq -r '.[] | select(any(.targets[].kind[]; . == "lib" or . == "proc-macro"))
  | "\(.name)@\(.version) \(.metadata.docs.rs.features // [] | join(","))"' <<<"$packages" |
while read -r row features; do
  name=${row%@*} version=${row#*@}
  echo "::group::$name [$features]"
  cd "$work/$name-$version"
  rm -f Cargo.lock
  CARGO_HOME="$work/cargo-home-$name" cargo generate-lockfile --quiet "${patches[@]}"
  CARGO_HOME="$work/cargo-home-$name" cargo fetch --quiet "${patches[@]}"
  CARGO_HOME="$work/cargo-home-$name" RUSTDOCFLAGS="--cfg docsrs -D warnings" \
    cargo +nightly rustdoc --lib --offline \
    ${features:+--features "$features"} -Zrustdoc-map "${patches[@]}" </dev/null
  cd "$root"
  echo "::endgroup::"
done
