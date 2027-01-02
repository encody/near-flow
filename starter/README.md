# near-flow starter

A minimal near-flow contract: [`cargo near new`](https://github.com/near/cargo-near)'s template, with
near-flow from crates.io. Copy this folder to start your own.

```sh
cargo install cargo-near-flow       # the same 0.x version as near-flow
cargo test --lib                    # unit tests, with FlowTester
cargo near-flow profile             # sandbox tests; writes flow-gas.lock
cargo near build non-reproducible-wasm
```

Rerun `cargo near-flow profile` after changing a flow: the build needs its gas in `flow-gas.lock`.
The [getting-started walkthrough](../docs/getting-started.md) explains each piece, and the
[guide](../docs/guide.md) the whole API.
