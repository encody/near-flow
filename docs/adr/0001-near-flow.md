# ADR 0001: near-flow — async/await cross-contract calls for NEAR

- **Status:** Proposed
- **Date:** 2026-11-17

## Status and context

**Scope:** a companion crate to `near-sdk`; no changes to the NEAR runtime or protocol.

Cross-contract calls are the hardest part of writing NEAR contracts in Rust today. With `near-sdk`, one logical operation is split across several functions joined by hand-built promise chains. The recurring problems:

| Problem | What goes wrong today |
| --- | --- |
| Manual chaining | Each step is a separate method; the chain is built by hand with `.then()` |
| Gas | Static gas per call and callback is easy to forget or miscompute, and real usage varies between runs |
| Naming | No convention for callback names; they spread across files and modules |
| When to panic | Unclear whether a callback should panic, and what a panic reverts |
| Collecting results | `#[callback_result]` arguments are rigid; the alternative is indexing `env::promise_result(i)` by hand |
| Readability | Branching callback graphs are hard to follow, especially across modules |
| `#[private]` | Required on almost every callback and easy to forget, which opens a spoofed-callback hole |
| Concurrency | Each receipt commits on its own, so state must be locked or passed through callback args by hand |

The goal is to remove all eight without leaving the `near-sdk` ecosystem.

## Decision

We will build **near-flow**, a proc-macro crate on top of `near-sdk` that lets a contract method be written as an `async fn`. Each `.await` on a cross-contract call is a receipt boundary. The macro rewrites the function into a resumable state machine and serializes the suspended state into the callback's arguments.

Key commitments:

- **Native `.await`.** It is already a Rust keyword, editors and rustfmt handle it, and it has no other meaning inside a NEAR contract.
- **Coexists with `near-sdk`.** `#[near_flow::flows]` sits above `#[near]` and emits ordinary near-sdk methods.
- **No user-written callbacks.** Each flow gets generated `__flow_<name>_resume` and `__flow_<name>_finalize` methods, always `#[private]`.
- **Implicit message passing.** Locals that live across an `.await` travel to the next step in the continuation. There is no message type to learn.
- **Typed compensation.** A type implements `Compensate` once. Wrapped in a `Guard<T>`, it is kept if the flow ends `Ok`, and compensated automatically if the flow returns `Err` or a step panics.
- **The finalizer is always on.** Every resume step is followed by a finalizer receipt, so a panicking step can never leave a guard uncompensated. This is not optional.
- **Flow code never panics on purpose.** It returns `Err`; the framework compensates, commits, and then marks the flow failed.
- **Gas is budgeted up front**, from a gas lockfile measured in sandbox tests.

## Developer-facing syntax

A flow reads as straight-line code; every `.await` marks a point where other transactions may run.

```rust
#[near_flow::ext(json)]
trait FungibleToken {
    #[payable]
    fn ft_transfer(&mut self, receiver_id: AccountId, amount: U128, memo: Option<String>);
    fn ft_balance_of(&self, account_id: AccountId) -> U128;
}

#[near_flow::flows]
#[near]
impl Exchange {
    pub async fn withdraw(&mut self, token: AccountId, amount: U128) -> Result<U128, WithdrawError> {
        let user = env::predecessor_account_id();
        let _w = self.debit(&user, &token, amount.0)?;           // Guard<Withdrawal>: the refund is armed

        FungibleToken::at(&token)
            .ft_transfer(user, amount, None)
            .deposit(ONE_YOCTO)
            .await                                               // receipt boundary; `_w` travels with the flow
            .map_err(|Reverted| WithdrawError::TransferFailed)?; // reverted: `_w` is refunded automatically

        Ok(amount)                                               // kept: the tokens left
    }
}
```

### Call primitives

| Form | Meaning | NEAR mapping |
| --- | --- | --- |
| `call.await` | Run the call, resume with `Result<Result<T, Unreadable>, Reverted>` (`Result<(), Reverted>` for `Call<()>`) | `call.then(resume).then(finalize)` |
| `join!(a, b, ...).await` | Run in parallel, resume with a tuple of per-call results | `promise_and`, then `.then(resume).then(finalize)` |
| `return call.forward()` | Tail call; the caller receives the callee's result | Scheduled by the finalizer via `promise_return` |
| `call.detach()` | Fire and forget, no resume | Plain promise, no `then` |
| `flow::signal::<T>(name).await` | Wait for data from a later transaction or a relayer | `promise_yield_create` / `promise_yield_resume` |

There is no `select!` or race primitive: NEAR runs a callback only after every joined receipt has resolved.

### Rules the macro enforces

- Locals that live across an `.await` must be owned and implement `BorshSerialize` and `BorshDeserialize`.
- Borrows cannot cross an `.await`. This falls out of the transform: a borrow cannot be serialized.
- `self` is reloaded from storage after every `.await`. Anything read before it may have changed.
- v1 allows `.await` in statement position, `let` bindings, `if`/`match` arms and the tail. Loops containing `.await` need `#[flow(max_iterations = N)]` (v2).
- A flow that returns before its first `.await` completes in the same receipt and returns a plain value, compatible with `PromiseOrValue`.

## Integration with near-sdk

near-flow is a companion crate, not a new SDK: it rewrites flows into ordinary methods and lets `#[near]` do everything else.

**Macro ordering.** Rust expands outer attributes first, so `#[near_flow::flows]` must sit above `#[near]`. It turns each `async fn` into plain methods; `#[near]` then sees normal methods and handles state loading, saving and exports as today. Non-flow methods in the same `impl` block are untouched.

**Generated methods, per flow:**

| Method | Visibility | Role |
| --- | --- | --- |
| `<name>` | Public, as written | Runs step 0 up to the first `.await`, then schedules the call, resume and finalizer |
| `__flow_<name>_resume` | `#[private]` | Restores captured locals, reads typed results, runs the next step |
| `__flow_<name>_finalize` | `#[private]` | Judges the step's outcome, runs compensations, schedules the next step, forwards or rejects |
| `__flow_reject` | `#[private]`, one per contract | Panics with the flow's error so upstream callers see a failure |

Per-flow names avoid collisions across `impl` blocks and read clearly in explorers. All calls go through near-sdk's `Promise` and `function_call_weight`.

**Typed external interfaces.** near-sdk's `#[ext_contract]` builders return an untyped `Promise`. Two options:

- `#[near_flow::ext]` emits the normal `#[ext_contract]` module plus typed `Call<R>` wrappers.
- For existing ext modules: `ext_ft::ext(token).ft_balance_of(me()).returns::<U128>().await`.

The serializer (JSON or Borsh) comes from the trait annotation, matching near-sdk's `#[result_serializer]`.

## Lowering

The macro lowers each flow body to a control-flow graph of basic blocks, much as rustc lowers `async` to MIR. Each `.await` ends a step.

1. **Parse and validate** the body: `.await` only in the positions v1 allows; reject `select!`-like patterns.
2. **Build the CFG.** Branches that rejoin after an `.await` share their continuation, so code after an `if` is never duplicated.
3. **Liveness analysis** (syntactic) decides which locals cross each `.await`. Those locals, guards included, make up the step's captured set.
4. **Emit step code.** Step 0 goes into the public entry method; every other step becomes a `match` arm in `__flow_<name>_resume`.
5. **Hash each step's layout** (captured set plus CFG position) into a `SCHEMA_HASH`.

### Continuation encoding

```rust
#[derive(BorshSerialize, BorshDeserialize)]
pub struct Continuation {
    pub step: u16,
    pub schema: [u8; 8],      // SCHEMA_HASH of this step's layout
    pub vars: Vec<Vec<u8>>,   // one Borsh blob per captured local, guards included
}
```

Each captured variable is a separate Borsh blob, deserialized in the same function body where it is used. rustc therefore infers its type from later use, so flows need **no extra type annotations** except where inference is genuinely ambiguous.

By default the continuation travels in the callback arguments: no storage staking, no cleanup. `#[flow(stored)]` keeps it in contract state keyed by flow id instead, which allows inspection, cancellation and large captured state.

### Reloading `self`

After every `.await`, `self` is freshly loaded by `#[near]` and may have been changed by other transactions in between. An optional lint flags state read before an `.await` and relied on after it without re-validation.

## Receipt topology and failure semantics

Every resume step is followed by a finalizer, and **the finalizer, not the step, schedules whatever comes next**.

```mermaid
flowchart LR
    E["Entry: step 0<br/>runs to first .await"] --> C["External call k<br/>the callee's receipt"]
    C --> R["Resume step k<br/>restore locals, run"]
    R --> F["Finalize step k<br/>check result, act"]
    F -- "await: schedule call k+1,<br/>then resume, then finalize" --> C
    F --> FW["Forward<br/>schedule tail call"]
    F --> D["Done<br/>return the value"]
    F --> X["Fail or panic<br/>compensate guards, commit"]
    X --> RJ["__flow_reject<br/>caller sees failure"]
```

A resume step never schedules calls itself. It returns a `StepOutcome` to its finalizer, which acts on it and links the rest of the flow with `promise_return`, so the final result reaches the original caller.

```rust
enum StepOutcome {
    Await { calls: Vec<CallDescriptor>, next: Continuation }, // receiver, method, args, deposit, gas
    Forward(CallDescriptor),
    Done(Vec<u8>),
    Fail(Vec<u8>),
}
```

This makes the finalizer unambiguous. A `Failed` result always means the step itself panicked, never that a later call failed. The finalizer already holds the continuation, including every captured guard, so it can always compensate. The cost is one extra receipt hop per step, roughly one more block of latency. This is accepted: flows rarely make more than three cross-contract calls, so the added gas and latency are small.

| Situation | Detected by | What happens | Upstream caller sees |
| --- | --- | --- | --- |
| Entry (step 0) panics | Runtime | Whole transaction reverts; nothing was committed | Failure |
| An awaited call reverts | Resume step | Flow code receives `Err(Reverted)` and handles it, usually with `?` | Depends on the flow |
| Flow returns `Ok` | Generated exit code | Live guards are kept; state commits | The value |
| Flow returns `Err` | Generated exit code | Live guards are compensated in the same receipt, state commits, then `__flow_reject` panics | Failure |
| Resume step panics | Finalizer, via `Failed` | Step state reverted by the runtime; the finalizer compensates each captured guard; then reject | Failure |
| Finalizer fails | Must not happen | Reserved gas and an infallible `compensate` prevent it; lock TTL is the backstop | Failure |

The rule for flow authors: **never panic on purpose**. Return `Err`, and the framework compensates, commits and then reports the failure.

## Call results and decode failures

A call result separates the two ways a call can go wrong, because they need opposite handling: **did the callee's receipt revert, or did it commit with a result we can't read?**

```rust
// Outer Err: the callee's receipt reverted, so compensating is always correct.
// Inner Err: the callee committed, but its return value can't be read.
pub type CallResult<T> = Result<Result<T, Unreadable>, Reverted>;

pub struct Reverted;

#[non_exhaustive]
pub enum Unreadable {
    Undecodable { raw: Vec<u8> },  // bytes didn't decode as T
    TooLong(usize),                // result exceeded the length cap
}
```

`?` on the outer layer propagates only `Reverted`, and that is exactly the case where automatic compensation is right. Reaching the value forces a decision about `Unreadable`:

```rust
let w = self.debit(&user, &token, amount.0)?;                  // Guard<Withdrawal>

let shares = Pool::at(&pool).deposit(amount).await?;           // only Reverted propagates; `w` is refunded
match shares {
    Ok(shares) => { self.credit_shares(&user, shares); Ok(shares) }
    Err(_unreadable) => { w.commit(); Err(DepositError::Unreadable) } // pool committed: keep the debit
}
```

**Calls with no return value collapse.** For `Call<()>` (`ft_transfer` and most writes) there is nothing to decode, so ignoring the returned bytes is safe and the inner layer disappears: these calls resolve to `Result<(), Reverted>`.

**What existing code does.** The reference fungible-token resolver in `near-contract-standards` (`internal_ft_resolve_transfer`) treats a failed promise and an undeserializable `U128` the same way: both fall back to "the whole amount is unused". The refund is then capped at the transferred amount and at what the receiver still holds ([source](https://github.com/near/near-sdk-rs/blob/master/near-contract-standards/src/fungible_token/core_impl.rs)). NEAR's docs show the same hand-rolled `if let Ok(..) = serde_json::from_slice(..)` pattern, and note that `#[callback_unwrap]` panics if the value can't be cast ([docs](https://docs.near.org/ko/sdk/rust/cross-contract/callbacks)). Recent near-sdk versions add `PromiseError::TooLong` for results over the length limit ([near-sdk 5.25 source](https://docs.rs/crate/near-sdk/5.25.0/source/src/types/vm_types.rs)).

**Why not merge them.** The FT resolver gets away with it because its compensation is self-limiting. In general, treating an unreadable result as a revert would compensate an effect the callee already made, for example refunding a withdrawal after the tokens had left.

**Rules:**

- near-flow ships no `From<Unreadable>` impls. A second `?` on the inner layer compiles only if the flow's error type implements `From<Unreadable>`, which is a deliberate, visible choice made once.
- Results are read with a length cap (`promise_result_checked`), surfacing `Unreadable::TooLong` instead of running out of gas on a huge payload.

## Guards and locks

Message passing between steps is implicit: any local that lives across an `.await` travels in the continuation. On top of that, near-flow adds one thing: **typed compensation**. A type declares how to undo its effect once, and the flow's outcome decides whether that undo runs.

### `Compensate` and `Guard<T>`

```rust
pub trait Compensate: BorshSerialize + BorshDeserialize + Sized {
    type Contract;
    /// When true, compensate also runs when the flow ends Ok (used by lock guards to release).
    const ON_OK: bool = false;
    fn compensate(self, contract: &mut Self::Contract);  // infallible
    fn guard(self) -> Guard<Self> { Guard::new(self) }   // provided
}

pub struct Guard<T: Compensate>(/* T, registry id */);

impl<T: Compensate> Guard<T> {
    pub fn new(value: T) -> Self;
    pub fn commit(self) -> T;                            // keep the effect, whatever the outcome
    pub fn compensate(self, contract: &mut T::Contract); // undo it now
}
impl<T: Compensate> Deref for Guard<T> { type Target = T; /* read-only access */ }
```

The name comes from the saga pattern: a compensating action semantically undoes a step that has already committed, because a real rollback isn't possible across receipts.

### How a guard resolves

| Flow ends with | A guard that is still live is... |
| --- | --- |
| `Ok` | kept: the effect stands (unless `ON_OK`, as for locks) |
| `Err` | compensated automatically, in the same receipt |
| A panic in any later step | compensated by the finalizer |

The only explicit resolutions are the unusual cases: `commit()` for "`Err`, but keep the effect" and `compensate()` for "`Ok`, but undo it".

### Example: a withdrawal in user code

```rust
#[derive(BorshSerialize, BorshDeserialize)]
pub struct Withdrawal { user: AccountId, token: AccountId, amount: u128 }

impl Compensate for Withdrawal {
    type Contract = Exchange;
    fn compensate(self, c: &mut Exchange) { c.credit(&self.user, &self.token, self.amount) }
}

impl Exchange {
    // The only way to debit returns the guard, so a debit can't exist without its refund armed.
    fn debit(&mut self, user: &AccountId, token: &AccountId, amount: u128) -> Result<Guard<Withdrawal>, Insufficient> {
        /* adjust the balance */
        Ok(Withdrawal { user: user.clone(), token: token.clone(), amount }.guard())
    }
}
```

The invariant lives in the contract's own API: no call site writes a refund, so there is nothing to forget. Pairing a type with `Guard` happens once, where the value is created; flow code only ever receives the guard. near-flow never touches the balance.

Implementing `Compensate` only declares the undo; it arms nothing. `Withdrawal` stays a plain struct usable anywhere, and only a `Guard<Withdrawal>` carries the obligation. Two more patterns need no extra machinery:

```rust
// Different compensations over the same data: ordinary newtypes, one impl each.
pub struct Refund(Transfer);    impl Compensate for Refund  { /* credit the sender */ }
pub struct Reclaim(Transfer);   impl Compensate for Reclaim { /* debit the receiver */ }

// A name for the guarded type in signatures: a type alias.
pub type ArmedWithdrawal = Guard<Withdrawal>;
```

### How guards are tracked

- **Within a receipt.** `Guard::new` registers the guard in a per-receipt registry, with a function pointer for its type. When the flow exits, generated code walks the registry. Wasm is single-threaded, so this is just a static.
- **Across an `.await`.** A `Guard` is a captured local like any other. When it is deserialized in the next step it registers itself again, with its type inferred from how that step uses it.
- **On a panic.** The finalizer re-enters the step's resume arm in abort mode, which deserializes the captured guards (re-registering them) and runs their compensations.
- **Safety net.** A guard dropped mid-flow without being resolved panics in `Drop` at runtime, and the finalizer compensates it. A bug costs a failed transaction, never stuck funds.

This needs no compile-time `Drop` trick, no `panic = "abort"` requirement and no type-based detection of guards among the captured locals.

The wrapper is what makes this reliable. A bare `T: Compensate` could be built with a struct literal, moved into storage or another function, or destructured without the framework seeing, so on an `Err` exit it couldn't tell whether the value was still owed.

### Locks

`Locks<K>` covers steps that need exclusive access across an `.await`, such as a pool being rebalanced: `acquire(&k) -> Result<Guard<LockGuard<K>>, Locked>`. `LockGuard` sets `ON_OK = true`, so the lock is released on every exit: `Ok`, `Err` or panic. Lock state lives in storage so other transactions can see it, which means storage staking applies; locks record `created_at` and accept an optional `expires_after` as a recovery backstop.

## Gas

A flow checks up front that it has enough gas for its most expensive path, before it changes any state. Three mechanisms make that possible.

1. **Gas weights by default (NEP-264).** Every call and every resume gets a static minimum plus a weight, so unused gas is shared out automatically. `.gas(min)` and `.gas_weight(w)` are overrides, not requirements.
2. **Gas lockfile.** `cargo near-flow profile` runs the flows in sandbox tests and records, per step, the worst observed usage plus a margin in `flow-gas.lock`, stored next to the crate's `Cargo.toml` (see below). Real usage varies between runs, so the file holds bounds, not exact figures. The macro reads it at compile time; CI fails if a measured step exceeds its locked bound. Steps with no entry fall back to conservative defaults and produce a warning.
3. **Upfront budget check.** From the step graph and the lockfile, the macro computes the cost of the most expensive path, finalizers included. The entry method checks `prepaid_gas >= critical_path` before any side effect, so an underfunded transaction fails at once, not four receipts in with a lock held.

**Finalizer gas is reserved, not weighted.** Each finalizer gets a fixed amount counted on every path, so it can never be starved by a greedy step.

**Loops.** A loop containing `.await` has no computable budget without a bound, so it requires `#[flow(max_iterations = N)]` or it won't compile.

**Lockfile location.** One `flow-gas.lock` per contract crate, beside its `Cargo.toml`, not one per workspace:

- It describes one contract's compiled Wasm and storage layout, so it belongs with that crate.
- `cargo package` only includes files inside the crate directory. A workspace-level file would be missing when the crate is published, and the build would lose its gas bounds.
- Cross-contract costs don't need sharing: profiling runs the callees in the sandbox, so each call site's observed cost is recorded in the caller's own lockfile.
- Per-crate files avoid merge conflicts between teams working on different contracts.

## Upgrades, testing and observability

### Upgrades with flows in flight

A continuation serialized by version N can be resumed by version N+1, so every step layout is versioned.

- Each continuation carries its step's `SCHEMA_HASH`; a resume with an unknown hash fails in the finalizer, which then compensates its guards.
- When a flow's layout changes, old steps are kept with `#[flow(legacy = "<hash>")]` or migrated explicitly.
- The lockfile records which hashes have been deployed. The macro refuses to drop a hash that may still be in flight unless the developer confirms it.

### Testing

Flows are explicit state machines, so they can be driven off-chain with full control over ordering:

```rust
let mut t = FlowTester::new(contract);
let run = t.start(|c| c.withdraw(tok, U128(100)));
t.interleave(|c| c.withdraw(tok, U128(100)));       // concurrent tx between steps
run.resolve(0, Err(Reverted));
t.panic_next_step();                                  // exercise the finalizer path
assert_eq!(t.contract().balance_of(&user), 100);     // Withdrawal::compensate refunded the user
```

Deterministic interleaving tests are close to impossible with near-sdk today, and may be the largest practical win of this design.

### Observability

Each flow emits NEP-297 events with a flow id: `flow_started`, `flow_step` (step and outcome), `flow_compensated` (which guards ran) and `flow_completed`. Indexers can then reconstruct any flow from its events.

## Alternatives, open questions and rollout

### Alternatives considered

| Alternative | Why rejected |
| --- | --- |
| Replay execution (Temporal / Durable Functions style): rerun the real `async fn` from the start with a log of earlier results | State writes from earlier steps run again; gas grows quadratically with step count; needs strict determinism |
| Real Rust `Future`s with a custom executor | Compiler-generated futures hold references and are pinned in memory; they can't be serialized |
| Combinators with closures (`.then_map(\|r\| ...)`) | Closures can't be serialized either; this collapses back to today's named callbacks |
| A clean-room SDK replacing `near-sdk` | Unnecessary: macro ordering lets near-flow emit plain near-sdk methods |
| Optional finalizer | Rejected: a panicking step could leave guards uncompensated permanently, and NEAR gas is cheap |
| A new keyword such as `.await_receipt` | `.await` is already a keyword with full editor support and no other meaning in contracts |
| Balance primitives in the crate (a Debit/Ledger type, or pending-balance escrow records) | Outside the mandate of a control-flow crate. Contracts build their own balance logic on `Guard<T>` |
| `Baton<T>`: a must-use message wrapper, enforced by a compile-time `Drop` trick | Message passing is already implicit across `.await`. The trick gives late, misplaced errors and requires `panic = "abort"`; typed compensation with outcome-based defaults is safer and simpler |
| Inline compensation blocks (`flow::on_abort!(...)`) | Procedural and easy to forget at each call site; a `Compensate` impl declares the undo once, on the type |
| `impl !Drop` or `#[must_use]` alone for enforcement | Negative impls are nightly-only and don't prevent dropping; `#[must_use]` only catches immediate discards |
| A flat `CallError` enum plus a lint for `Undecodable` arms | A proc macro can't see which locals are guards, so the lint fires in flows with nothing to compensate; on stable it can only warn via a `#[deprecated]` workaround. Nesting the result encodes the distinction in types instead |
| A `#[near_flow::guarded]` attribute (on the record, or on a newtype) | `Guard<T>` already separates the plain type from the armed one; newtypes give multiple compensations and aliases give names. Not worth a macro that rewrites user types |

### Open questions

- [ ] Confirm whether near-sdk's `#[callback_result]` returns `Err` or panics on a decode failure, to document the behavioural difference.
- [ ] How should `flow::signal` authorize the resuming caller: a guard-like capability, or a plain access check in user code?
- [ ] Should the reload-`self` lint be on by default, and how noisy is it on real contracts?

### Decided

- **Finalizer after every step, scheduling the next step.** The extra hop per step is accepted; most flows make three or fewer cross-contract calls.
- **Implicit message passing plus typed compensation.** Captured locals carry messages between steps. `Compensate` + `Guard<T>` encode "undo on failure" in types, with defaults by outcome: kept on `Ok`, compensated on `Err` or panic. Named `Compensate` (the saga term) rather than `Abort`, because it runs on `Err` as well as on panics.
- **One gas lockfile per contract crate**, beside its `Cargo.toml` (see Gas).
- **Nested call results.** `Result<Result<T, Unreadable>, Reverted>`, collapsing to `Result<(), Reverted>` for `Call<()>`. `?` propagates only reverts, so no `Undecodable` lint is needed.
- **No `#[guarded]` attribute.** `Guard<T>` plus plain newtypes and type aliases is the API.

### Rollout

1. **v0.1:** typed `Call<R>`, `#[flows]` with `.await` in straight-line code and `if`/`match`, finalizer, `Reverted` / `Unreadable` call results, `Compensate` and `Guard<T>`, `Locks`, `FlowTester`.
2. **v0.2:** `join!`, `.forward()`, the gas lockfile and upfront budget check, schema hashes for upgrades.
3. **v0.3:** bounded loops, `flow::signal`, `#[flow(stored)]`, events.
4. Port one production contract flow (for example a withdraw path) and compare gas, latency and line count with the current callback version.
