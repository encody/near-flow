# Upgrades

Drain a contract's flows before deploying new code, with the primitives in
`near_flow::drain`, exposed in the contract's own admin methods (see `examples/exchange`):
1. `drain::start()` rejects new flows (other methods are unaffected);
2. poll `drain::is_complete(drain::DEFAULT_STALE_AFTER_BLOCKS)` until true (normally seconds);
3. deploy, in one transaction with a call to a migration method in the new code that calls
   `drain::assert_drained()` and then `drain::stop()`. `assert_drained` panics unless a drain
   is in progress and no flow is in flight, and a panic undoes the deploy, so this step is
   what makes the upgrade safe. Stopping the drain in the same call lets flows start as soon
   as the new code is live; `drain::stop()` on its own calls off an upgrade.

Each flow in flight has a storage record with its latest step's block height; a flow with no
progress for `stale_after_blocks` (500 by default) is *stuck*, which almost always means a bug
in near-flow or the contract. It no longer holds up `is_complete`, but `assert_drained` still
refuses it: `drain::stuck(..)` lists such flows and `drain::abandon(id, ..)` stops one for
good.

A deploy that skips this has only the schema hash to protect flows in flight. It covers each
flow's own code and step, the `#[flow(..)]` arguments and near-flow's encoding; a change to
them makes the flow's continuations fail (the caller sees a failure) instead
of running different code. Each `.await` also mixes in the layout of what it carries
(`MaxBorshSize::BORSH_LAYOUT`: field and variant names and types, in order), so a carried
type whose derived encoding changed is refused too, before it is decoded ([ADR 0006](adr/0006-carried-values-carry-their-layout.md)).
Anything else outside the flow isn't detected. So a contract that deploys without
`assert_drained` must bump `#[near_flow::flow(schema_version = N)]` whenever a change outside its
flows ([ADR 0005](adr/0005-flow-compatibility-is-declared.md)):
- changes the encoding of a carried type that the layout doesn't see: a hand-written Borsh
  or `MaxBorshSize` impl, a dependency's type whose impl borsh-bounded writes (near-sdk's
  `AccountId`, `PublicKey` and the like, after a near-sdk upgrade), or a field's
  `serialize_with`;
- changes the type of a `#[flow(unbounded)]` local, which has no layout;
- changes what a carried value means without changing its type;
- changes code that a flow runs before an `.await` and relies on after it.

Bumping it rejects every continuation the impl block's flows wrote before. It is per impl
block: a contract with several `#[flow]` blocks bumps each block whose flows the change
affects.

## Contracts that used `Locks`

near-flow no longer has `Locks` ([ADR 0009](adr/0009-no-locks.md)). A contract that kept one in its
state struct changes that struct's layout when it drops the field, so its `migrate` reads the old
state (a copy of the old struct, with a `Vec<u8>` where each `Locks` was) and writes the new one.
It can delete the lock records there too: they sit under each `Locks` prefix, and the list of a
flow's locks under `__nf:held:` followed by the flow id.
