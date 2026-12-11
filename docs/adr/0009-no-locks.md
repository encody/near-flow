# ADR 0009: No locks

- **Status:** Proposed
- **Date:** 2026-12-11
- **Amends:** [ADR 0001](0001-near-flow.md), Compensation and locks; [ADR 0005](0005-flow-compatibility-is-declared.md), [ADR 0006](0006-carried-values-carry-their-layout.md) and [ADR 0007](0007-gas-settings-are-profiled.md), where they say a flow's locks are released

## Context

ADR 0001 gave flows `Locks<K>`: `acquire(&k)` records the current flow as the holder of `k`, and near-flow releases every lock a flow holds when it ends, by the generated exit code, by the finalizer after a panic, or by `drain::abandon`. The motivating case was "a pool being rebalanced": a flow that needs state to itself across an `.await`.

Nothing in the repository needs it:

- The exchange's `audit` took a lock around two read-only `ft_balance_of` calls. It writes no state, so two audits at once are harmless.
- The probe took one to test that locks are released.
- The examples that do have concurrent state don't lock. `withdraw` debits the user before the transfer and credits them back if it reverts. `swap` takes an offer off the book before its transfers run, so no other take or cancel can reach it. The `fungible-token` example's `ft_transfer_call` moves the tokens first and refunds what the receiver doesn't use.

Those three exclude other transactions by message passing: the state a flow works on leaves shared storage and travels in the flow's locals (its continuation), and comes back in the branch that handles a revert. While it is in the flow, nothing else can reach it. That is the model near-flow already has for compensation (ADR 0001: "message passing between steps is implicit").

Locks add a second, weaker model beside it:

- A lock excludes only code that asks for it. Plain methods, and flows that forget, go straight past.
- A caller that loses a race gets `Locked` and has to retry; there is no queue.
- Two locks taken in different orders by two flows deadlock until an expiry, which is optional.
- Every lock is a storage record plus an entry in a per-flow list, and costs storage staking and gas in every finalizer.

## Decision

**near-flow has no locks.** `Locks`, `Locked` and the per-flow lock list are removed, and so is the release in `drain::end_flow`. Flow ids remain, allocated at a flow's first `.await`, for draining.

**The guide documents the pattern instead.** Before an `.await`, take what the flow works on out of shared state (debit the balance, remove the offer from the book, move the pool into a local) and carry it across; put it back in the `else` or `match` arm that handles a revert, and on the success path wherever it belongs.

A flow that has to refuse a second caller writes that state itself: a pool checked out of its map is absent, and `get` says so.

## Consequences

- One concurrency model, the one compensation already uses: what a flow holds is in its carried locals, bounded and visible in the continuation, and what it gives back is in the branch under the call.
- A panic in a resume step after the move-out leaves the moved state out (the step reverts; the values in its continuation are gone). This is the exposure ADR 0001 already accepts for a panic inside an `else` branch, and it is recovered the same way, by an administrative method. A lock would have been released, but over state whose compensation never ran, which is not safer.
- A contract that used `Locks` (none outside this repository) has to migrate when it upgrades. `Locks<K>` was a field of its state struct, stored as its prefix, so the new struct without it doesn't decode the old state: its `migrate` reads the old layout and writes the new one, without the field. Its lock records stay in storage as dead keys (under each `Locks` prefix, and `__nf:held:<id>`), costing staking until the migration deletes them; near-flow can't, since the prefixes are the contract's.
- The finalizer does less: ending a flow drops one in-flight record. Where earlier ADRs say that ending a flow, or a finalizer, "releases the flow's locks", read "ends the flow". The finalizer still exists to report a panicked step as a failure, which is why ADR 0001's rejection of an optional finalizer stands.

## Alternatives considered

| Alternative | Why not |
| --- | --- |
| Keep `Locks`, with a design pass | No example or user needs it, and it promotes a second concurrency model beside message passing. It can come back as an ADR with a case that the move-out pattern can't express |
| A public flow id and an end-of-flow hook, from which users build locks | The hook's only use is user-built locks: compensation already runs in the flow's own branches, and a hook after a panic can't see the panicked step's values, so it can't compensate either. It would also put user code in the finalizer, which must not fail (ADR 0001) and has a fixed reservation (ADR 0007), so the hook would need its own gas bound and its own failure handling. That is more machinery than `Locks`, for the same feature |
| Keep the flow id public alone | Without a hook, nothing can run when a flow ends by panicking, so it doesn't make locks buildable. Its other uses (logging, keys of per-flow storage) have no example yet |
