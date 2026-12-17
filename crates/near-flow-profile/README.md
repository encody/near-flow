# near-flow-profile

Gas profiling for [near-flow](https://crates.io/crates/near-flow): the `flow-gas.lock` format,
and (feature `sandbox`) `sandbox`, a runner for a contract's sandbox tests, with [near-kit](https://docs.rs/near-kit) as the client. It
deploys contracts built with the installed [`cargo near`](https://github.com/near/cargo-near#installation)
and, under `cargo near-flow profile`, records every receipt the sandbox ran.

```toml
[dev-dependencies]
near-flow-profile = { version = "0.1", features = ["sandbox"] }
```

See [profiling](https://github.com/encody/near-flow/blob/main/docs/gas.md#profiling-flow-gaslock) for how sandbox tests cooperate
with the profiler.
