# ADR 0008: A receipt runs at most one flow

- **Status:** Accepted
- **Date:** 2026-12-09
- **Amends:** [ADR 0001](0001-near-flow.md), flows' entry methods as ordinary methods; [ADR 0007](0007-gas-settings-are-profiled.md), how profiling pairs a receipt's tags

## Context

A flow's entry method is an ordinary Rust method. A flow's step, a helper or a plain `#[near]` method could call it directly. It then ran the other flow's step 0 synchronously, in the caller's receipt, and returned a `PromiseOrValue` that can't be awaited (#27):

```rust
pub async fn settle(&mut self, oracle: AccountId, token: AccountId) -> Result<(), Error> {
    let _ = self.refresh(oracle); // refresh's step 0 runs now, in this receipt
    let Ok(_) = ext_ft::ext_awaitable(token).ft_transfer(..).deposit(ONE_YOCTO).await else { .. };
    Ok(())
}
```

That is unlike `async fn` anywhere else in Rust, where nothing runs until `.await`. It also broke profiling: one receipt held both flows' tags and calls, and the profiler matched each schedule tag's calls against the receipt's children from the first. `settle`'s `ft_transfer` was measured on `refresh`'s `get_price` receipts, so its bound could be too low with `--check` and the tests passing. A plain method starting two flows did the same. Supporting it took state the runtime saved and restored around every step (`OuterFlow`), and nesting rules in the profiler.

## Decision

**At most one flow's step runs per receipt.** A flow's entry method called where a flow already ran in the receipt panics: from another flow's step, or a second entry call in one method. A compile error alone can't catch helpers or other impl blocks, so the check is at run time, in `begin_step`. On chain and in `FlowTester`'s simulated receipts, a receipt's end is known. A native test outside the tester has no receipts, so there each step counts as its own: a flow started inside another is still refused, and two entry calls in a row are not. The message names the flow and the two ways out:

- **To start a flow from a flow, `.await` a call to the contract's own account** through an `#[near_flow::ext]` interface. The other flow then runs in its own receipts, with its own plan, and the caller resumes with its result. Awaiting the entry method itself (`self.refresh(oracle).await`) is a compile error: `PromiseOrValue` isn't `Awaitable`, and the error's note points here.
- **Logic two flows share goes in a plain method**, which costs no receipt. The awaited part stays in each flow:

  ```rust
  pub async fn refresh(&mut self, oracle: AccountId) -> Result<u64, Error> {
      let Ok(price) = ext_oracle::ext_awaitable(oracle).get_price().await else { return Err(Error::Oracle) };
      Ok(self.apply_price(price))
  }
  fn apply_price(&mut self, price: u64) -> u64 { self.price = price; price }
  ```

**The macro doesn't lower `self.flow(..).await`.** A self-call is a receipt with its own deposit, gas and result cap. An `ext` interface for the contract shows that and takes the same settings as any call. A rewrite would hide a receipt behind a method call that looks local.

**A failed flow reaches its caller as `Reverted`.** A flow ending in `Err` fails its last receipt, as near-sdk's `#[handle_result]` does for a plain method, so an awaiting caller sees `Reverted`. A flow whose callers need its error returns it as a value: a return type that isn't a `Result` (an enum of outcomes, say). Nothing changes for flows called from outside.

### What goes away

- The runtime's `OuterFlow`, `outer_flow` and `restore_flow`. A step leaves the flow state empty when it ends, and the tester starts each simulated receipt from empty state.
- The profiler's tag nesting (`schedule_tags`): a receipt's entry or resume tag ends with its receipt's one schedule tag.
- `FlowTester::interleave` returning several runs: a transaction starts at most one flow, so it returns an `Option`.
- The drain check's exception for an entry called from a flow in flight.

## Consequences

- Starting a flow from a flow costs a receipt, and the caller's budget pays for that call as for any other. Most code that did it wants a plain method instead, which costs nothing.
- A contract that started two flows from one method needs two transactions, or one flow that does both.
- Each receipt holds one flow's calls, so profiling measures every call on its own receipts.

## Alternatives considered

| Alternative | Why not |
| --- | --- |
| Keep nested starts and fix the profiler's pairing | The receipt's children interleave both flows' calls in the order they are scheduled. Pairing them needs the runtime to log which child is whose. That keeps `OuterFlow`, and nested flows still run eagerly, unlike `async fn` |
| A compile error for calling an entry method in a flow | It can't see helpers, other impl blocks or plain methods. The run-time check covers all of them; the `Awaitable` diagnostic covers the direct `.await` |
| Lower `self.flow(..).await` to a self-call | Hides a receipt and its settings behind what reads as a local call. It is also more macro for one pattern: "we don't want too much magic" |
| Return an awaited flow's `Err` as a value | Changes what every flow returns to every caller, not only to flows. A flow can return its errors as values today |
