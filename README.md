# near-flow

**Cross-contract calls on NEAR, written as `async fn`s. Less code to audit, no gas
benchmarks by hand, and mistakes caught before deployment.**

## The problem

On NEAR, a contract that calls another contract can't wait for the answer. The call runs in
a later receipt, and its result arrives in yet another one: a callback, which starts from
scratch. So every cross-contract operation is split by hand into an entry method and one
callback per call. Every value the callback needs is threaded through its arguments. Every
callback gets a static gas figure that someone measured, or guessed. And the recovery logic
lives far from the call it recovers from.

That code is where the bugs are: a callback that forgets to refund, a value threaded wrongly,
a gas constant that was enough until the state grew, a failure that reverts the very refund it
just made. It is also the code auditors spend their time on.

## The solution

near-flow lets you write the operation as one `async fn`, with `.await` at each call. The
macro splits it into receipts, carries the locals across each `.await`, and generates the
callbacks. The recovery for a failed call is the `else` branch right under it.

A withdrawal: debit the user, send the tokens, refund if the transfer reverts.

**Before: near-sdk.** The callback is a separate method, the state it needs travels as
arguments, its gas is a guess, and it can't fail without also undoing its refund:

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

**After: near-flow.** One function, read top to bottom:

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

### Less code, and simpler code to audit

A flow is the operation as you'd describe it: call, check, recover, continue. No callback
methods, no state threaded through arguments, no `env::promise_result`, no static gas
constants. The recovery for each call sits directly under it, with the values it needs still
in scope, so a reviewer checks one function top to bottom instead of following a chain
across methods. Fewer lines means a cheaper audit, and a simpler shape leaves less room for
bugs.

### No gas benchmarks by hand

`cargo near-flow profile` runs your sandbox tests and measures the gas every receipt and call
in every flow uses. It writes them, with a safety margin, to `flow-gas.lock`. The macro reads
that file at build time and gives each flow a budget covering its most expensive path. The
entry method checks the budget before anything runs, so a transaction with too little gas fails
up front instead of stopping halfway through. When the code changes, you re-run the profiler;
`--check` keeps the lockfile honest in CI.

### Mistakes caught before they reach the chain

near-flow turns runtime surprises into build errors:

- **Every call path is tested, or it doesn't build.** A wasm build fails if any receipt or
  call a flow can make was never reached by a test, or if a flow's code changed since it was
  profiled. Untested paths can't ship by accident.
- **Sizes are bounded.** Values carried across an `.await` need a maximum size
  (`BoundedVec`, `BoundedString`, `#[derive(MaxBorshSize)]`), and the compiler checks that
  they fit. Parameters, call arguments and results are capped too. The budget charges every
  size at its bound, so an input larger than the tests used can't push a flow past its gas.
- **Loops are bounded.** A loop that awaits must say how many times it may run
  (`#[max_iterations(N)]`), or it doesn't compile.
- **Failures can't be ignored.** Every awaited call returns a result that says whether the
  callee reverted, and leaving it unchecked is a warning.
- **Locks always release.** A flow's locks are released however it ends, including a panic.
- **Upgrades are safe.** Flows in flight can be drained before a deploy, and a flow whose
  code changed refuses to resume from old state rather than run the wrong code.

## Getting started

### Install

near-flow isn't on crates.io yet:

```toml
[dependencies]
near-sdk = "5.30"
near-flow = { git = "https://github.com/encody/near-flow" }
near-flow-standards = { git = "https://github.com/encody/near-flow" } # NEP interfaces, optional

[dev-dependencies]
near-flow = { git = "https://github.com/encody/near-flow", features = ["tester"] }
```

```bash
cargo install --git https://github.com/encody/near-flow cargo-near-flow
```

### A flow

Put `#[near_flow::flow]` above `#[near]` on the impl block, `use near_flow::prelude::*`, and
make a method `async`. Each `.await` on a call resolves to
`Result<Result<T, Unreadable>, Reverted>`: the outer `Err` means the callee reverted, the
inner one that its result didn't decode. Methods that aren't `async` are plain near-sdk
methods, untouched, so you can adopt near-flow one method at a time.

Beyond a single call: `join!(a, b).await` runs calls in parallel, `join_at_most::<N, _>(calls)`
a bounded list of them, `#[max_iterations(N)]` bounds a loop that awaits, `call.forward()` is
a tail call and `call.detach()` fire-and-forget. See [the guide](docs/guide.md).

### Compensation and locks

A panic reverts only the step that panicked. Compensation goes in a `let ... else` or `match`
on the `.await` and commits with that step; there is no compensation primitive. `Err` from
the first step reverts the transaction; from a later step, the step commits and then the
flow fails.

`Locks` guard state while a flow is in flight, and are released when the flow ends however
it ends:

```rust
pub async fn audit(&mut self, token: AccountId) -> Result<U128, AuditError> {
    self.audits.acquire(&token).map_err(|_| AuditError::Busy)?;  // one audit per token at a time
    let held = ext_ft::ext_awaitable(token).ft_balance_of(env::current_account_id()).await??;
    Ok(held)
}
```

### Typed interfaces

`#[near_flow::ext(ext_ft)]` replaces near-sdk's `#[ext_contract(ext_ft)]` and expands to it.
`ext_ft::ext(..)` is still near-sdk's builder; `ext_ft::ext_awaitable(account)` is the typed
one that you `.await`:

```rust
#[near_flow::ext(ext_ft)]
trait FungibleToken {
    fn ft_transfer(&mut self, receiver_id: AccountId, amount: U128, memo: Option<BoundedString<256>>);
    fn ft_balance_of(&self, account_id: AccountId) -> U128;
}
```

[`near-flow-standards`](near-flow-standards) has bounded interfaces for NEP-141, 145, 171 and
245; [`near-flow-mpc-signer`](near-flow-mpc-signer) one for NEAR's MPC signer.

### Profiling gas

```bash
cargo near-flow profile            # run the tests, write flow-gas.lock beside each contract
cargo near-flow profile --check    # in CI: write nothing, fail if anything outgrew its bound
```

Your sandbox tests cooperate in two lines: build the contracts with
`--features near-flow/profile` when `near_flow_profile::profiling()` is true, and pass each
transaction's result to `near_flow_profile::record` (see
[`examples/sandbox-tests`](examples/sandbox-tests)). Where the tests can't see the worst case,
such as a callee that differs from the one they use, `.reserve_gas(g)` and `.exact_gas(g)`
adjust a call; `#[flow(unprofiled)]` opts out a flow that no test can reach. See
[docs/gas.md](docs/gas.md).

## Crates

| Crate | What |
| --- | --- |
| [`near-flow`](near-flow) | The runtime: `Call`, `join!`, `Locks`, `drain`, `FlowTester`, and the macros |
| [`near-flow-macros`](near-flow-macros) | `#[flow]` and `#[ext]` (use them through `near-flow`) |
| [`near-flow-standards`](near-flow-standards) | Bounded `#[ext]` interfaces for NEAR's token and storage standards |
| [`near-flow-mpc-signer`](near-flow-mpc-signer) | A bounded `#[ext]` interface for the MPC signer (chain signatures) |
| [`near-flow-profile`](near-flow-profile) | The `flow-gas.lock` format, and `record` for sandbox tests |
| [`cargo-near-flow`](cargo-near-flow) | `cargo near-flow profile` |
| [`borsh-bounded`](borsh-bounded) | `MaxBorshSize`, `MaxJsonLen` and the bounded collections (derives in `borsh-bounded-derive`) |

Examples: [`exchange`](examples/exchange) (withdrawals, `join!`, locks, upgrades),
[`fungible-token`](examples/fungible-token) (NEP-141 with `ft_transfer_call` as a flow) and
[`swap`](examples/swap) (atomic swaps between two tokens), with end-to-end tests in
[`examples/sandbox-tests`](examples/sandbox-tests).

## Documentation

- [Guide](docs/guide.md): the full API, and the rules and limitations
- [Gas](docs/gas.md): budgets, profiling and gas settings
- [Upgrades](docs/upgrades.md): draining flows and schema versions
- [Testing](docs/testing.md): `FlowTester`, sandbox tests, building contracts
- [How it works](docs/implementation.md), and the design decisions in [`docs/adr`](docs/adr)

## License

MIT or Apache-2.0, at your option.
