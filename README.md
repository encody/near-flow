# near-flow

Write NEAR cross-contract calls as `async fn`s with `.await`, on top of
[`near-sdk`](https://docs.rs/near-sdk). The macro splits the function into receipts at
each `.await`, carries the locals that cross it, and generates the callbacks. Compensation
is ordinary code in the branch that sees a call fail, with the values it needs still in
scope. Every flow has a gas budget, measured from your tests and checked before it starts,
so a flow doesn't run out of gas halfway.

## Before and after

A withdrawal: debit the user, send the tokens, refund if the transfer reverts.

**near-sdk.** The callback is a separate public method, the state it needs travels as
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

**near-flow.** One function:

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

## Install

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

## A flow

Put `#[near_flow::flow]` above `#[near]` on the impl block, `use near_flow::prelude::*`, and
make a method `async`. Each `.await` on a call resolves to
`Result<Result<T, Unreadable>, Reverted>`: the outer `Err` means the callee reverted, the
inner one that its result didn't decode. Locals that cross an `.await` need a bound on their
size (`BoundedVec`, `BoundedString`, `#[derive(MaxBorshSize)]`), so the continuation always
fits. Methods that aren't `async` are plain near-sdk methods, untouched.

Beyond a single call: `join!(a, b).await` runs calls in parallel, `join_at_most::<N, _>(calls)`
a bounded list of them, `#[max_iterations(N)]` bounds a loop that awaits, `call.forward()` is
a tail call and `call.detach()` fire-and-forget. See [the guide](docs/guide.md).

## Compensation and locks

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

## Typed interfaces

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

## Gas profiling

`cargo near-flow profile` runs your sandbox tests and records the worst gas each receipt and
call used, plus a margin, in `flow-gas.lock` beside the contract's `Cargo.toml`. The macro
reads it at build time to give each flow a budget, which the entry checks before anything
runs. A wasm build fails without the lockfile, or if a flow changed since it was profiled; `--check` verifies the
lockfile in CI. Where tests can't see the worst case, `.reserve_gas(g)` and `.exact_gas(g)`
adjust a call, and `#[flow(unprofiled)]` opts a flow out. See [docs/gas.md](docs/gas.md).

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
