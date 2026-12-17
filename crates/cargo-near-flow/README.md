# cargo-near-flow

Cargo subcommands for [near-flow](https://crates.io/crates/near-flow) contracts:

```bash
cargo install cargo-near-flow

cargo near-flow profile            # run the sandbox tests, write flow-gas.lock beside each contract
cargo near-flow profile --check    # in CI: write nothing, fail if anything outgrew its bound
cargo near-flow budget [<flow>]    # what each flow's budget is made of, from your unit tests
cargo near-flow check-wasm <wasm>  # fail if a release Wasm is larger than the profiled one, or built by another rustc
```

See the [gas docs](https://github.com/encody/near-flow/blob/main/docs/gas.md).
