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
- **The finalizer is always on.** Every resume step is followed by a finalizer receipt, so a panicking step can never leave locks or batons stranded. This is not optional.
- **Flow code never panics on purpose.** It returns `Err`; the framework compensates, commits, and then marks the flow failed.
- **A must-use message primitive.** `Baton<T>` carries obligations from one step to the next and cannot be dropped, which the compiler enforces. What it means (balances, refunds) is user code. Locks exist only for mutual exclusion.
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
        self.debit(&user, &token, amount.0)?;                    // the contract's own balance logic
        let baton = Baton::new(Withdrawal { user: user.clone(), token: token.clone(), amount: amount.0 });

        let res = FungibleToken::at(&token)
            .ft_transfer(user, amount, None)
            .deposit(ONE_YOCTO)
            .await;                                              // receipt boundary; `baton` travels with the flow

        let w = baton.take();                                    // forgetting this line is a compile error
        match res {
            Ok(()) => Ok(amount),
            Err(CallError::Failed) => {
                self.credit(&w.user, &w.token, w.amount);        // refund
                Err(WithdrawError::TransferFailed)
            }
            Err(e) => Err(WithdrawError::Unknown(e)),            // callee committed: no refund
        }
    }
}
```

### Call primitives

| Form | Meaning | NEAR mapping |
| --- | --- | --- |
| `call.await` | Run the call, resume with `Result<T, CallError>` | `call.then(resume).then(finalize)` |
| `join!(a, b, ...).await` | Run in parallel, resume with a typed tuple of results | `promise_and`, then `.then(resume).then(finalize)` |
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
| `__flow_<name>_finalize` | `#[private]` | Judges the step's outcome, aborts batons, schedules the next step, forwards or rejects |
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
3. **Liveness analysis** (syntactic) decides which locals cross each `.await`. Those locals, batons included, make up the step's captured set.
4. **Emit step code.** Step 0 goes into the public entry method; every other step becomes a `match` arm in `__flow_<name>_resume`.
5. **Hash each step's layout** (captured set plus CFG position) into a `SCHEMA_HASH`.

### Continuation encoding

```rust
#[derive(BorshSerialize, BorshDeserialize)]
pub struct Continuation {
    pub step: u16,
    pub schema: [u8; 8],      // SCHEMA_HASH of this step's layout
    pub vars: Vec<Vec<u8>>,   // one Borsh blob per captured local, batons included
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
    F --> X["Fail or panic<br/>abort batons, commit"]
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

This makes the finalizer unambiguous. A `Failed` result always means the step itself panicked, never that a later call failed. The finalizer already holds the continuation, including every captured baton, so it can always compensate. The cost is one extra receipt hop per step, roughly one more block of latency. This is accepted: flows rarely make more than three cross-contract calls, so the added gas and latency are small.

| Situation | Detected by | What happens | Upstream caller sees |
| --- | --- | --- | --- |
| Entry (step 0) panics | Runtime | Whole transaction reverts; nothing was committed | Failure |
| An awaited call fails | Resume step | Flow code receives `Err(CallError::Failed)` and handles it | Depends on the flow |
| Flow returns `Ok` | Finalizer | State commits; an unconsumed `Baton` is a compile error on every exit | The value |
| Flow returns `Err` | Finalizer | State commits, then `__flow_reject` panics | Failure |
| Resume step panics | Finalizer, via `Failed` | Step state reverted by the runtime; `Abort::abort` called on each captured `Baton`; then reject | Failure |
| Finalizer fails | Must not happen | Reserved gas and infallible `abort` prevent it; lock TTL is the backstop | Failure |

The rule for flow authors: **never panic on purpose**. Return `Err`, and the framework compensates, commits and then reports the failure.

## Call results and decode failures

An undecodable result is an `Err`, matching ecosystem convention, but it is a **distinct variant** from `Failed`, because the callee's state did commit.

```rust
#[non_exhaustive]
pub enum CallError {
    Failed,                        // the callee's receipt failed and its changes reverted
    Undecodable { raw: Vec<u8> },  // the callee committed; its return value can't be read
    TooLong(usize),                // result exceeded the length cap
}
```

**What existing code does.** The reference fungible-token resolver in `near-contract-standards` (`internal_ft_resolve_transfer`) treats both cases the same way: a failed promise and an undeserializable `U128` both fall back to "the whole amount is unused". The refund is then capped at the transferred amount and at what the receiver still holds ([source](https://github.com/near/near-sdk-rs/blob/master/near-contract-standards/src/fungible_token/core_impl.rs)). NEAR's docs show the same hand-rolled `if let Ok(..) = serde_json::from_slice(..)` pattern, and note that `#[callback_unwrap]` panics if the value can't be cast ([docs](https://docs.near.org/ko/sdk/rust/cross-contract/callbacks)). Recent near-sdk versions add `PromiseError::TooLong` for results over the length limit ([near-sdk 5.25 source](https://docs.rs/crate/near-sdk/5.25.0/source/src/types/vm_types.rs)).

**Why not merge the variants.** The FT resolver gets away with it because its compensation is self-limiting. In `withdraw`, treating `Undecodable` as `Failed` would refund the withdrawal after the tokens had already left, paying the user twice.

**Rules:**

- `?` and `Err(_)` treat every variant as failure, so the convention holds by default.
- On `Undecodable`, the flow author decides explicitly what to do with any batons; nothing is refunded automatically.
- `Call<()>` accepts empty bytes as success: methods such as `ft_transfer` return nothing.
- Results are read with a length cap (`promise_result_checked`), surfacing `TooLong` instead of running out of gas on a huge payload.

## Batons and locks

near-flow provides one primitive for passing obligations between steps: `Baton<T>`, a message the compiler won't let you drop. Each step either takes the baton or hands it on. What the message means (a withdrawal in progress, a refund owed) is entirely up to the contract.

### `Baton<T>`

```rust
#[must_use]                            // also warns when a baton is discarded unbound
pub struct Baton<T: Abort>(/* T */);

impl<T: Abort> Baton<T> {
    pub fn new(value: T) -> Self;
    pub fn take(self) -> T;            // the only way to consume it
}
impl<T: Abort> Deref for Baton<T> { type Target = T; /* read-only access */ }

/// Called by the finalizer if the step holding this baton panics.
pub trait Abort: BorshSerialize + BorshDeserialize {
    type Contract;
    fn abort(self, contract: &mut Self::Contract);
}
```

That is the whole API. Balances, refunds and transfers are user code built on top of it.

### How "must be used" is enforced

- **Within a step, by the compiler.** `Baton<T>`'s `Drop` references an associated const that panics at compile time, so any code path that could drop a `Baton` fails to build. Every branch, early return and `?` must call `take()` or hand the baton on.
- **Across an `.await`, by the macro.** Captured locals are moved into the continuation (serialized, then `mem::forget`), so carrying a `Baton` to the next step is not a drop.
- **On a panic, by the finalizer.** A panicking step's changes revert, but batons it received from the previous step are still owed. The finalizer re-enters that step's resume arm in abort mode, where the captured locals deserialize with their inferred types, and calls `Abort::abort` on each `Baton` among them (selected at compile time).

Caveats:

- The error is raised after monomorphization: it appears on `cargo build` but not always on `cargo check`, and it points at near-flow's `Drop` impl rather than the offending line. The macro adds a syntactic check for the common mistakes so most errors name the binding.
- It requires `panic = "abort"`, which NEAR's release profiles already use. With unwinding, every call that might panic while a `Baton` is live would need drop glue.
- `mem::forget` and `Box::leak` can still get around it. That is deliberate misuse and out of scope.
- `#[must_use]` alone is not enough: it only warns when a value is discarded in the same statement, not when a bound value is dropped on some later path.

### Example: a withdrawal in user code

```rust
#[derive(BorshSerialize, BorshDeserialize)]
struct Withdrawal { user: AccountId, token: AccountId, amount: u128 }

impl Abort for Withdrawal {
    type Contract = Exchange;
    fn abort(self, c: &mut Exchange) { c.credit(&self.user, &self.token, self.amount) }
}
```

The flow debits the balance itself, wraps a `Withdrawal` in a `Baton`, and decides after the `.await` whether to credit it back (see Developer-facing syntax). near-flow never touches the balance.

### Locks

`Locks<K>` covers steps that need exclusive access across an `.await`, such as a pool being rebalanced: `acquire(&k) -> Result<Baton<LockGuard<K>>, Locked>`. A lock guard is just a `Baton` whose `Abort` releases the lock, so the same rules apply. Lock state lives in storage so other transactions can see it, which means storage staking applies; locks record `created_at` and accept an optional `expires_after` as a recovery backstop.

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

- Each continuation carries its step's `SCHEMA_HASH`; a resume with an unknown hash fails in the finalizer, which then aborts its batons.
- When a flow's layout changes, old steps are kept with `#[flow(legacy = "<hash>")]` or migrated explicitly.
- The lockfile records which hashes have been deployed. The macro refuses to drop a hash that may still be in flight unless the developer confirms it.

### Testing

Flows are explicit state machines, so they can be driven off-chain with full control over ordering:

```rust
let mut t = FlowTester::new(contract);
let run = t.start(|c| c.withdraw(tok, U128(100)));
t.interleave(|c| c.withdraw(tok, U128(100)));       // concurrent tx between steps
run.resolve(0, Err(CallError::Failed));
t.panic_next_step();                                  // exercise the finalizer path
assert_eq!(t.contract().balance_of(&user), 100);     // Withdrawal::abort refunded the user
```

Deterministic interleaving tests are close to impossible with near-sdk today, and may be the largest practical win of this design.

### Observability

Each flow emits NEP-297 events with a flow id: `flow_started`, `flow_step` (step and outcome), `flow_aborted` (batons aborted) and `flow_completed`. Indexers can then reconstruct any flow from its events.

## Alternatives, open questions and rollout

### Alternatives considered

| Alternative | Why rejected |
| --- | --- |
| Replay execution (Temporal / Durable Functions style): rerun the real `async fn` from the start with a log of earlier results | State writes from earlier steps run again; gas grows quadratically with step count; needs strict determinism |
| Real Rust `Future`s with a custom executor | Compiler-generated futures hold references and are pinned in memory; they can't be serialized |
| Combinators with closures (`.then_map(\|r\| ...)`) | Closures can't be serialized either; this collapses back to today's named callbacks |
| A clean-room SDK replacing `near-sdk` | Unnecessary: macro ordering lets near-flow emit plain near-sdk methods |
| Optional finalizer | Rejected: a panicking step could strand locks or batons permanently, and NEAR gas is cheap |
| A new keyword such as `.await_receipt` | `.await` is already a keyword with full editor support and no other meaning in contracts |
| Balance primitives in the crate (a Debit/Ledger type, or pending-balance escrow records) | Outside the mandate of a control-flow crate. Contracts build their own balance logic on `Baton<T>` |
| `impl !Drop` or `#[must_use]` alone for must-use enforcement | Negative impls are nightly-only and don't prevent dropping; `#[must_use]` only catches immediate discards |

### Open questions

- [ ] Confirm whether near-sdk's `#[callback_result]` returns `Err` or panics on a decode failure, to document the behavioural difference.
- [ ] How should `flow::signal` authorize the resuming caller: a guard-like capability, or a plain access check in user code?
- [ ] Should the reload-`self` lint be on by default, and how noisy is it on real contracts?
- [ ] Can the macro's syntactic check catch enough mistakes that the post-monomorphization error is rarely the one people see? If not, fall back to a runtime panic in `Drop`, which the finalizer already makes safe.

### Decided

- **Finalizer after every step, scheduling the next step.** The extra hop per step is accepted; most flows make three or fewer cross-contract calls.
- **A minimal must-use message primitive, named `Baton<T>`.** A plain noun that says what the value does (it is handed to the next step); `Must` read like a trait and could be taken to mean "must be executed". `Baton<T>` plus the `Abort` trait is the whole API; balance handling stays in user code. `Locks` are for mutual exclusion only.
- **One gas lockfile per contract crate**, beside its `Cargo.toml` (see Gas).

### Rollout

1. **v0.1:** typed `Call<R>`, `#[flows]` with `.await` in straight-line code and `if`/`match`, finalizer, `CallError`, `Baton<T>` and `Abort`, `Locks`, `FlowTester`.
2. **v0.2:** `join!`, `.forward()`, the gas lockfile and upfront budget check, schema hashes for upgrades.
3. **v0.3:** bounded loops, `flow::signal`, `#[flow(stored)]`, events.
4. Port one production contract flow (for example a withdraw path) and compare gas, latency and line count with the current callback version.
