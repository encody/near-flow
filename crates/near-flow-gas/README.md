# near-flow-gas

[near-flow](https://crates.io/crates/near-flow)'s gas cost model (the protocol's fees and
calibrated prices) and the format of a flow's budget breakdown. The `#[flow]` macro plans budgets
with it, the runtime charges with it, and `cargo near-flow` checks it against the network and
reads the breakdowns. Most users never depend on it directly.

See the [gas docs](https://github.com/encody/near-flow/blob/main/docs/gas.md).
