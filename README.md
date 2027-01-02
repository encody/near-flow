# near-flow

**Cross-contract calls on NEAR, written as `async fn`s. Less code to audit, no gas
benchmarks by hand, and mistakes caught before deployment.**

## The problem

A NEAR contract can't wait for another contract's answer: the result arrives in a separate
callback receipt. So each cross-contract operation is hand-split into an entry method and a
callback per call, with state threaded through arguments, a static gas constant per callback,
and recovery logic far from the call it recovers from. That code is where the bugs are, and
where audits spend their time.

## The solution

Write the operation as one `async fn`. The macro splits it at each `.await`, carries the
locals across, and generates the callbacks.

A withdrawal: debit the user, send the tokens, refund if the transfer reverts.

**Before: near-sdk.** Two methods, state re-sent as arguments, a guessed gas constant, and
the callback can't fail without reverting its own refund:

```rust
#[near]
impl Exchange {
    pub fn withdraw(&mut self, token: AccountId, amount: U128) -> Promise {
        let user = env::predecessor_account_id();
        self.debit(&user, &token, amount.0).expect("insufficient balance");
        ext_ft::ext(token.clone())
            .with_attached_deposit(ONE_YOCTO)
            .ft_transfer(user.clone(), amount, None)
            .then(Self::ext(env::current_account_id())
                .with_static_gas(Gas::from_tgas(10))                // enough? who knows
                .on_withdraw(user, token, amount))                  // re-send what the callback needs
    }

    #[private]
    pub fn on_withdraw(
        &mut self,
        user: AccountId,
        token: AccountId,
        amount: U128,
        #[callback_result] result: Result<(), PromiseError>,
    ) -> U128 {
        if result.is_err() {
            self.credit(&user, &token, amount.0);
            return U128(0);                                         // panicking would revert the refund
        }
        amount
    }
}
```

**After: near-flow.**

```rust
#[near_flow::flow]
#[near]
impl Exchange {
    pub async fn withdraw(&mut self, token: AccountId, amount: U128) -> Result<U128, WithdrawError> {
        let user = env::predecessor_account_id();
        self.debit(&user, &token, amount.0)?;

        let Ok(_) = ext_ft::ext_awaitable(token.clone())
            .ft_transfer(user.clone(), amount, None)
            .deposit(ONE_YOCTO)
            .await                                                  // a receipt boundary
        else {
            self.credit(&user, &token, amount.0);                   // reverted: refund, in plain sight
            return Err(WithdrawError::TransferFailed);              // the refund commits; the flow fails
        };

        Ok(amount)
    }
}
```

## Why near-flow

- **Less code to audit.** No callbacks, no `env::promise_result`, no threaded state, no gas
  constants. Each call's recovery sits directly under it, so a flow reads top to bottom.
- **No manual gas benchmarks.** `cargo near-flow profile` measures every receipt and call from
  your sandbox tests into `flow-gas.lock`. Each flow gets a budget for its most expensive path,
  checked at entry, so an underfunded transaction fails before anything commits. `--check`
  guards it in CI.
- **Errors at build time, not on chain:**
  - a wasm build fails if any receipt or call a flow can make was never reached by a test, or
    its code changed since it was profiled;
  - values carried across an `.await` have size bounds the compiler checks, and the budget
    charges parameters, arguments and results at their bounds;
  - a loop that awaits needs `#[max_iterations(N)]`;
  - every awaited result says whether the callee reverted, and is `#[must_use]`;
  - every flow ends exactly once, however it ends, and drains and schema hashes keep upgrades from resuming
    old flows with new code.

## Getting started

The [walkthrough](docs/getting-started.md) goes from an empty directory to a deployed flow. In short:

### Install

```toml
[dependencies]
near-sdk = "5.33"
near-flow = "0.1"
near-flow-ext-nep = "0.1" # NEP interfaces, optional

[dev-dependencies]
near-flow = { version = "0.1", features = ["tester"] }
near-flow-profile = { version = "0.1", features = ["sandbox"] } # sandbox tests, for profiling
```

```bash
cargo install cargo-near-flow
```

`cargo-near-flow` and `near-flow` must have the same 0.x version: a `flow-gas.lock` written by
one is read by the other.

### Write a flow

- Put `#[near_flow::flow]` above `#[near]` on the impl block, `use near_flow::prelude::*`, and
  make a method `async`. Methods that aren't `async` stay plain near-sdk methods, so adoption
  can be one method at a time.
- Declare interfaces with `#[near_flow::ext(ext_ft)]` in place of `#[ext_contract(ext_ft)]`,
  and `.await` calls made with `ext_ft::ext_awaitable(account)`.
  [`near-flow-ext-nep`](ext/near-flow-ext-nep) ships them for NEP-141, 145, 171 and 245.
- An awaited call is `Result<Result<T, Unreadable>, Reverted>`. Recover in a `let ... else` or
  `match` on it; that code commits with its step. A panic reverts only its own step.
- `join!(a, b)` and `join_all::<N, _>(calls)` run calls in parallel; `call.forward()` is a
  tail call and `call.detach()` fire-and-forget.
- There are no locks: a flow moves what it works on out of shared state before an `.await`,
  as `withdraw` debits first ([concurrency](docs/guide.md#the-api)).

### Profile gas

```bash
cargo near-flow profile            # run the tests, write flow-gas.lock beside each contract
cargo near-flow profile --check    # in CI: write nothing, fail if anything outgrew its bound
cargo near-flow budget [<flow>]    # what each flow's budget is made of, from your unit tests
```

Sandbox tests run their bodies in `near_flow_profile::sandbox`, which deploys contracts built
with the installed [`cargo near`](https://github.com/near/cargo-near#installation) and, when
profiling, records every receipt the sandbox ran ([example](examples/sandbox-tests)). For worst
cases tests can't reach, use `.reserve_gas(g)` / `.exact_gas(g)`; to opt a flow out, `#[flow(unprofiled)]`.

## Crates

| Crate | What |
| --- | --- |
| [`near-flow`](crates/near-flow) | The runtime: `Call`, `join!`, `drain`, `FlowTester`, and the macros |
| [`near-flow-macros`](crates/near-flow-macros) | `#[flow]` and `#[ext]` (use them through `near-flow`) |
| [`near-flow-ext-nep`](ext/near-flow-ext-nep) | Bounded `#[ext]` interfaces for NEAR's token and storage NEPs |
| [`near-flow-ext-mpc-signer`](ext/near-flow-ext-mpc-signer) | A bounded `#[ext]` interface for the MPC signer (chain signatures) |
| [`near-flow-profile`](crates/near-flow-profile) | The `flow-gas.lock` format, and `record` for sandbox tests |
| [`near-flow-gas`](crates/near-flow-gas) | The gas cost model and the budget breakdown format, shared by the crates above |
| [`cargo-near-flow`](crates/cargo-near-flow) | `cargo near-flow profile`, `budget` and `check-wasm` |
| [`borsh-bounded`](crates/borsh-bounded) | `MaxBorshSize`, `MaxJsonLen` and the bounded collections (derives in `borsh-bounded-derive`) |

The `near-flow-ext-*` crates, in `ext/`, are split by what each one follows. NEPs are frozen, so every
NEP interface shares `near-flow-ext-nep` and one version. An interface that follows a deployed
contract's source changes when that contract does, so it gets its own crate and its own
releases.

Examples: [`exchange`](examples/exchange) (withdrawals, `join!`, upgrades),
[`fungible-token`](examples/fungible-token) (NEP-141 with `ft_transfer_call` as a flow),
[`swap`](examples/swap) (atomic swaps between two tokens) and
[`portfolio`](examples/portfolio) (balances across many tokens, read at once with `join_all`),
with end-to-end tests in
[`examples/sandbox-tests`](examples/sandbox-tests). [`starter`](starter) is a contract made from
`cargo near new`'s template, with near-flow from crates.io: the smallest project that tests,
profiles and builds a flow.

## Documentation

- [Getting started](docs/getting-started.md): from an empty directory to a deployed flow
- [API reference](https://docs.rs/near-flow) on docs.rs
- [Guide](docs/guide.md): the full API, and the rules and limitations
- [Gas](docs/gas.md): budgets, profiling and gas settings
- [Upgrades](docs/upgrades.md): draining flows and schema versions
- [Production](docs/production.md): fee changes, gas reports and security considerations
- [Testing](docs/testing.md): `FlowTester`, sandbox tests, building contracts
- [How it works](docs/implementation.md), and the design decisions in [`docs/adr`](docs/adr)

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
