# Testing and building

## Off-chain: `FlowTester`

`FlowTester` (feature `tester`, for `[dev-dependencies]`) drives flows off-chain step by
step: resolve calls, interleave transactions, simulate panics. Pending calls are read back
from near-sdk's mocked receipts. `t.trace()` / `t.print_trace()` give a full off-chain
trace, with call arguments, results and return values. `run.budget()` gives what the run's budget is
made of ([gas.md](gas.md#reading-a-budget)). See
[`examples/exchange/tests`](../examples/exchange/tests).

```toml
[dev-dependencies]
near-flow = { git = "https://github.com/encody/near-flow", features = ["tester"] }
```

`FlowTester` reverts the contract struct when a step panics or step 0 returns `Err`, but not
raw storage writes made through near-sdk collections.

## This repository

```bash
cargo test
```

Contracts for the NEAR VM need `--cfg near` (near-sdk ≥ 5.2x) and MVP wasm:

```bash
RUSTFLAGS="--cfg near -C link-arg=-s -C target-cpu=mvp" cargo build --release --target wasm32-unknown-unknown -p near-flow-example-exchange
```

## On a sandbox node

The sandbox tests ([`examples/sandbox-tests`](../examples/sandbox-tests)) build the contracts
this way, download a sandbox node and run real receipts:

```bash
cargo test -p near-flow-sandbox-tests
```

The sandbox node raises its open-file limit to 65535 at startup and fails if the
environment's hard limit is lower.

They also feed the gas profiler. Each `flow-gas.lock` records its contract's Wasm size,
so the build is reproducible: `rust-toolchain.toml` pins the Rust version, and the
tests add `--remap-path-prefix` for the Cargo home and the toolchain's standard
library source, whose paths panic messages embed. To re-measure this repository's lockfiles:

```bash
cargo run -p cargo-near-flow -- near-flow profile -- -p near-flow-sandbox-tests
```

How a contract's own sandbox tests cooperate with the profiler is in
[gas.md](gas.md#profiling-flow-gaslock).
