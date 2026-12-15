# near-flow-profile

Gas profiling for [near-flow](https://crates.io/crates/near-flow): the `flow-gas.lock` format,
and (feature `sandbox`) `record`, which a contract's near-workspaces sandbox tests call on each
transaction result so that `cargo near-flow profile` can measure every receipt and call.

```toml
[dev-dependencies]
near-flow-profile = { version = "0.1", features = ["sandbox"] }
```

See [profiling](https://github.com/encody/near-flow/blob/main/docs/gas.md#profiling-flow-gaslock) for how sandbox tests cooperate
with the profiler.
