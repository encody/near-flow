# ADR 0001: near-flow — async/await cross-contract calls for NEAR

- **Status:** Accepted; amended by [ADR 0008](0008-a-receipt-runs-one-flow.md) (a receipt runs one flow) and [ADR 0009](0009-no-locks.md) (no locks)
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
- **Coexists with `near-sdk`.** `#[near_flow::flow]` sits above `#[near]` and emits ordinary near-sdk methods.
- **No user-written callbacks.** Each flow gets generated `__flow_<name>_resume` and `__flow_<name>_finalize` methods, always `#[private]`.
- **Implicit message passing.** Locals that live across an `.await` travel to the next step in the continuation. There is no message type to learn.
- **Compensation is ordinary code.** A call's result says whether the callee reverted. Undo work goes in a `let ... else` or `match` directly on the `.await`. There is no compensation primitive.
- **The finalizer is always on.** Every resume step is followed by a finalizer receipt, so a panicking step always ends the flow cleanly: its locks are released and the caller sees a failure. This is not optional.
- **Each step schedules its own next call.** Calls are built and scheduled in the receipt that creates them, because a `Promise` can't be serialized and handed to another receipt. Finalizers nest and unwind once the flow ends; only the outermost one reports to the caller.
- **Flow code never panics on purpose.** It returns `Err`; the step's changes (including any refund) commit, and the flow is then marked failed.
- **Gas is budgeted up front**, from a gas lockfile measured in sandbox tests.

## Developer-facing syntax

A flow reads as straight-line code; every `.await` marks a point where other transactions may run.

```rust
#[near_flow::ext(ext_ft)]                                // wraps near-sdk's #[ext_contract(ext_ft)]
trait FungibleToken {
    fn ft_transfer(&mut self, receiver_id: AccountId, amount: U128, memo: Option<String>);
    fn ft_balance_of(&self, account_id: AccountId) -> U128;
}

#[near_flow::flow]
#[near]
impl Exchange {
    pub async fn withdraw(&mut self, token: AccountId, amount: U128) -> Result<U128, WithdrawError> {
        let user = env::predecessor_account_id();
        self.debit(&user, &token, amount.0)?;                    // the contract's own balance logic

        let Ok(_) = ext_ft::ext_awaitable(token.clone())         // typed sibling of near-sdk's ext()
            .ft_transfer(user.clone(), amount, None)             // pick the method
            .deposit(ONE_YOCTO)                                  // then configure the call
            .await                                               // receipt boundary; Ok(_): committed, return value ignored
        else {
            self.credit(&user, &token, amount.0);                // reverted: refund, in plain sight
            return Err(WithdrawError::TransferFailed);
        };

        Ok(amount)                                               // the tokens left; the debit stands
    }
}
```

### Call primitives

| Form | Meaning | NEAR mapping |
| --- | --- | --- |
| `call.await` | Run the call, resume with `Result<Result<T, Unreadable>, Reverted>` | `call.then(resume).then(finalize)` |
| `join!(a, b, ...).await` | Run in parallel, resume with a tuple of per-call results | `promise_and`, then `.then(resume).then(finalize)` |
| `join_at_most::<N, _>(calls).await` | Run the first `N` calls (any `IntoIterator` of calls of one type) in parallel, resume with a `Vec` of per-call results | As `join!` |
| `return call.forward()` | Tail call; the caller receives the callee's result. The flow's locks are released before the call runs | `call.then(__flow_wrap)`, scheduled by the step and returned via `promise_return` |
| `call.detach()` | Fire and forget, no resume | Plain promise, no `then` |
| `flow::signal::<T>(name).await` | Wait for data from a later transaction or a relayer | `promise_yield_create` / `promise_yield_resume` |

There is no `select!` or race primitive: NEAR runs a callback only after every joined receipt has resolved.

### Loops

A loop containing `.await` must state how many times it may run, and it stops there:

```rust
if orders.len() > 10 {
    return Err(TooManyOrders); // refuse up front, while nothing has happened
}
#[max_iterations(10)]
for order in orders {
    let Ok(_) = ext_ft::ext_awaitable(order.token).ft_transfer(order.to, order.amount, None).deposit(ONE_YOCTO).await
    else {
        // compensate for this order, as for any call
    };
}
```

- **One rule for every loop: it runs at most `N` times.** On a `for` loop the bound works like `.take(N)` on its items; on `while` and `while let`, like `iter < N &&` in front of the condition; on `loop`, like a `break` once `N` iterations have run. After `N` iterations the loop ends, its condition isn't evaluated again, and the code after it runs. Stopping at the bound and ending naturally look the same.
- **The bound is on the loop**, so a flow can have several loops, nested or not. `#[flow]` removes the attribute before the compiler sees it. A loop containing `.await` without one doesn't compile.
- **Code decides what stopping early means.** Stopping at the bound is silent, so wherever dropping work would be wrong, the flow says so in code:
  - A `for` loop over input checks its length before the loop, while nothing has happened (above). Items past `N` are consumed by the loop's `take(N)` and dropped, so nothing after the loop can tell they existed. Iterating `drain(..)` empties the collection. That can be what a flow wants (process the first `N` pending entries and discard the rest), so near-flow doesn't warn about it.
  - A loop that drains state leaves the rest in place for code after it to see: after `while let Some(k) = self.queue.pop()`, `!self.queue.is_empty()` means the bound stopped it. The condition is never run a further time, so nothing is popped and lost.
- **Reaching a bound is traced.** A loop that stops at its bound records the note `loop at src/lib.rs:42 reached its bound (10)` with the `trace` feature (see Debug tracing, Notes), and the same note appears in `FlowTester`'s trace, so tests and explorers both show it. Whether there would have been an iteration `N + 1` is unknown: finding out would mean evaluating the condition or taking another item, which is what stopping avoids.
- **Why stop deliberately.** The budget covers `N` iterations. Without a stop, iteration `N + 1` would succeed or run out of gas depending on how much gas the caller attached, and running out of gas reverts the whole step, including iteration `N`'s work after its `.await`. Stopping by control flow at the head of the loop keeps the bound exact and lets iteration `N` commit.
- **`for` loops** collect `expr.into_iter().take(N)` into a `Vec` when the loop starts, so their items must be Borsh like anything else that crosses an `.await`. Taking `N` items up front consumes that much of the iterator before the first iteration, and an iterator that acts when dropped acts in full: `drain(..)` empties its collection. `while`, `while let` and `loop` need nothing extra: their state is ordinary locals. `break` and `continue` become jumps to the loop's exit or head, as branches jump to a join.
- **A bounded loop has no value.** `let x = loop { .. break v; }` would have nothing to give when the bound stops it, so `break value` doesn't compile in one; the loop assigns a variable declared before it instead.
- **`#[max_iterations(0)]`** doesn't compile: that loop never runs. Neither does a constant bound that is 0, which the compiler checks: the macro can't evaluate a constant, so the budget figures it prints count one as at least 1. The same goes for `N` in `join_at_most::<N, _>`.
- **Nested loops** are supported; their bounds multiply.
- **Cost.** Each iteration's `.await`s leave finalizers pending until the flow ends, and each takes about three blocks. A loop of N calls costs about N times a single call in gas and latency, so the 1 Pgas cap allows about 100 iterations of one call with measured bounds (see Gas, Depth). Independent calls belong in `join_at_most`, not a loop.

**`join_at_most::<N, _>(calls)`** runs the first `N` calls in parallel: one resume step and one finalizer for all of them, about three blocks in total. Calls past `N` are never created or sent, as with `.take(N)`, and nothing afterwards can tell they existed, so a flow that must not drop any checks the count first:

```rust
if accounts.len() > 5 {
    return Err(TooManyAccounts);
}
let reads = join_at_most::<5, _>(accounts.iter().map(|a| ext_ft::ext_awaitable(ft.clone()).ft_balance_of(a.clone()))).await;
```

Sending all `N` is traced like a loop reaching its bound. The budget reserves for all `N` calls however many are sent, so a mostly empty `join_at_most::<128, _>` still needs its full budget. `N` caps how many calls are made, not how many run at once. Unlike a loop, every call is decided before any result arrives, results come back together, and compensation for any mix of committed and reverted calls happens in that one step; other transactions can't run between the calls. `N` times the receipts per element (a `join!` element has several) is at most 128, the protocol's limit on the receipts a callback can wait for (`max_number_input_data_dependencies`), checked at compile time. The call must be written in the `.await` itself, so the gas plan sees `N`: awaiting a local that was initialized with `join_at_most` or `join!` (and not shadowed since) is an error at that `.await`, and each `.await` also checks, when the contract is built, that the calls it makes are the ones its plan reserves for.

**Naming.** The bound is a const generic so that it reads as a constant at the call site, at the cost of `_` for the call type: Rust can't name one generic argument of a function and infer the rest. `join_at_most`, like Rust's macro-for-tuples and function-for-iterables split (`join!` and `join_all` in `futures`), keeps `join!` for a fixed set of calls. "At most" is the loops' wording too, and unlike `max`, `limit` or `bounded` it can't be read as a concurrency limit.

### Rules the macro enforces

- Locals that live across an `.await` must be owned and implement `BorshSerialize` and `BorshDeserialize`.
- Borrows cannot cross an `.await`. This falls out of the transform: a borrow cannot be serialized.
- `self` is reloaded from storage after every `.await`. Anything read before it may have changed.
- **Where `.await` may appear.** In v1, the only thing evaluated before an `.await` in its statement is the call builder itself. Postfix operations on the result (`.map_err(..)`, `?`) and the `let ... else` / `match` around it are fine: they become the start of the next step. `foo(a(), call.await)` is rejected, because `a()` would have to run in the previous step.
- v1 allows `.await` in statement position, `let` and `let ... else` bindings, `match` scrutinees, `if`/`match` arms and the tail. Loops containing `.await` need a bound (v0.3; see Loops).
- A flow that returns before its first `.await` completes in the same receipt and returns a plain value, compatible with `PromiseOrValue`.

### What `Err` means in each step

- **Step 0 (before the first `.await`):** returning `Err` reverts the step, as near-sdk's `#[handle_result]` does today. Nothing external has happened yet, so the transaction simply fails.
- **Later steps:** returning `Err` commits the step's changes, so refunds written in an `else` branch persist, and then fails the flow through `__flow_reject`. The generated resume method therefore never hands the user's `Result` to near-sdk directly: near-sdk panics on `Err`, which would revert the refund. It reports the outcome in a `FlowOutcome` value instead (see Receipt topology).

## Integration with near-sdk

near-flow is a companion crate, not a new SDK: it rewrites flows into ordinary methods and lets `#[near]` do everything else.

**Macro ordering.** Rust expands outer attributes first, so `#[near_flow::flow]` must sit above `#[near]`. It turns each `async fn` into plain methods; `#[near]` then sees normal methods and handles state loading, saving and exports as today. Non-flow methods in the same `impl` block are untouched.

**Generated methods, per flow:**

| Method | Visibility | Role |
| --- | --- | --- |
| `<name>` | Public, as written | Runs step 0 up to the first `.await`, then schedules the call, resume and finalizer |
| `__flow_<name>_resume` | `#[private]`, Borsh arguments | Restores carried locals, reads typed results, runs the next step. Then either schedules the next call with its own resume and finalizer and returns that promise, or returns a `FlowOutcome` |
| `__flow_<name>_finalize` | `#[private]` | Catches a panic in its resume step and releases the flow's locks. An inner finalizer passes the `FlowOutcome` up; the outermost returns the value or schedules `__flow_reject` |
| `__flow_wrap` | `#[private]`, one per contract | Follows a `.forward()` call and turns its result into a `FlowOutcome` |
| `__flow_reject` | `#[private]`, one per contract | Panics with the flow's error so upstream callers see a failure |

Per-flow names avoid collisions across `impl` blocks and read clearly in explorers. All calls go through near-sdk's `Promise` and `function_call_weight`.

**Typed external interfaces.** near-flow builds on near-sdk's `#[ext_contract]` rather than defining its own interface format. `#[ext_contract]` traits already declare return types, but the generated methods return an untyped `Promise`; near-sdk's own docs note that strongly typed promises were never implemented. near-flow adds only the missing piece.

**`#[near_flow::ext(..)]`** replaces `#[ext_contract(..)]` on a trait and expands to it, so one declaration gives both near-sdk's untyped builder and a typed one:

```rust
#[near_flow::ext(ext_ft)]
pub trait FungibleToken {
    fn ft_transfer(&mut self, receiver_id: AccountId, amount: U128, memo: Option<String>);
    fn ft_balance_of(&self, account_id: AccountId) -> U128;

    #[result_serializer(borsh)]            // honoured: results of this method are decoded as Borsh
    fn ft_snapshot(&self) -> Snapshot;
}

// Expands to, roughly:
#[ext_contract(__near_sdk_ext_ft)]         // near-sdk's macro, under a private module name
pub trait FungibleToken { /* unchanged, minus near-flow's own attributes such as #[max_result_len] */ }

pub mod ext_ft {
    pub use super::__near_sdk_ext_ft::*;   // near-sdk's ext(), ext_on() and builder type, unchanged
    pub fn ext_awaitable(account_id: AccountId) -> FungibleTokenAwaitable { /* typed builder */ }
}
```

- **`ext_ft::ext_awaitable(account)`** is the typed entry point. It sits beside near-sdk's own `ext()` and `ext_on()`, so autocomplete on `ext_ft::ext` shows it where people already look. Its methods return `Call<R>` instead of `Promise`.
- **near-sdk's untyped path still works**: `ext_ft::ext(account).with_attached_deposit(..).ft_transfer(..)` is unchanged, for code outside flows.
- **Configuration comes after the method**, so a call reads in order: pick the contract, pick the method, configure it, await it. `Call<R>` has `.deposit(..)`, `.gas(..)` and `.gas_weight(..)`.
- **Argument and result encoding stay near-sdk's.** `Call<R>` is built lazily. When it is scheduled, it applies the stored settings with near-sdk's own `with_attached_deposit` / `with_static_gas` / `with_unused_gas_weight`, then calls near-sdk's generated method. Results are decoded as JSON unless the method carries `#[result_serializer(borsh)]`.
- **`Call<R>` is a thin wrapper around `near_sdk::Promise`** (built lazily, as above) plus a marker for `R`, with `From<Call<R>> for Promise` and `Into<PromiseOrValue<R>>`, so it still composes with `.then`, `.and` and method returns. It is designed so it could be upstreamed, or replaced if near-sdk adds typed promises.

**Escape hatches for untyped promises.** Traits you can't annotate (near-contract-standards' interfaces, near-sdk-abi output, your own contract's `Self::ext`) and inline-built promises become awaitable at the end of the chain. Nearly all data on NEAR is JSON or Borsh, so there are exactly three forms:

| Method | Decodes as | Resolves to |
| --- | --- | --- |
| `.returns::<R>()` | JSON (near-sdk's default) | `Result<Result<R, Unreadable>, Reverted>` |
| `.returns_borsh::<R>()` | Borsh | `Result<Result<R, Unreadable>, Reverted>` |
| `.returns_raw()` | Nothing: the raw bytes | `Result<Result<Vec<u8>, Unreadable>, Reverted>` |

```rust
// An interface from another crate, which can't be annotated:
let balance = ext_ft_core::ext(token.clone()).ft_balance_of(env::current_account_id()).returns::<U128>().await;

// An inline-built promise with a Borsh result:
let Ok(Ok(snapshot)) = Promise::new(pool.clone())
    .function_call("snapshot".to_string(), vec![], NearToken::from_yoctonear(0), Gas::from_tgas(10))
    .returns_borsh::<Snapshot>()
    .await
else { .. };
```

These wrap a `Promise` that near-sdk has already built, so deposit and gas are set on near-sdk's builder before the method, as usual. The post-method `.deposit(..)` / `.gas(..)` setters exist only on calls started with `ext_awaitable`.

**Raw bytes on typed calls.** `.raw()` on any `Call<R>` skips decoding and turns it into a `Call<Vec<u8>>`, for example `ext_ft::ext_awaitable(token).ft_balance_of(env::current_account_id()).raw().await`. Raw results keep the nested shape so they compose with `join!` and the usual patterns; since nothing is decoded, the only possible `Unreadable` is `TooLong`.

**Result length cap.** Every result is read with a length cap, so an untrusted callee can't make a resume step decode an arbitrarily large payload and run out of gas before its `let ... else` branch runs. near-sdk has no default (`promise_result_checked` always takes an explicit `max_len`), and near-contract-standards hand-picks 42 bytes for a JSON `U128`. near-flow uses one static default, **16 KiB**, overridable at three levels:

```rust
// 1. Per contract:
#[near_flow::flow(max_result_len = 4096)]
#[near]
impl Exchange { .. }

// 2. Per method, on the interface declaration:
#[near_flow::ext(ext_ft)]
pub trait FungibleToken {
    #[max_result_len(42)]                  // the longest JSON-encoded U128
    fn ft_balance_of(&self, account_id: AccountId) -> U128;
}

// 3. Per call:
ext_ft::ext_awaitable(token).ft_snapshot().max_result_len(256 * 1024).await;
```

The cap is static rather than derived from the remaining gas, so whether a result decodes never depends on how much gas the caller attached. A result over the cap resolves to `Unreadable::TooLong`.

**Ecosystem survey (November 2026).** No existing crate types the result of a cross-contract call:

| Library | Provides | Typed result? |
| --- | --- | --- |
| near-sdk `#[ext_contract]` / `Promise` | Interface traits and the call builder | No: methods return an untyped `Promise` |
| near-sdk-abi | Generates `#[ext_contract]` traits from ABI JSON | No: typed arguments only; last release 0.1.0, January 2023 |
| near-contract-standards | NEP implementations and their ext traits | No |
| near-sdk-contract-tools | Derive macros for standards, access control, events | Nothing for call results |

## Lowering

The macro lowers each flow body to a control-flow graph of basic blocks, much as rustc lowers `async` to MIR. Each `.await` ends a step.

1. **Parse and validate** the body: `.await` only in the positions v1 allows; reject `select!`-like patterns. `syn` 2 parses `let ... else` natively (`LocalInit::diverge`).
2. **Build the CFG.** Branches that rejoin after an `.await` share their continuation, so code after an `if` is never duplicated.
3. **Liveness analysis** (syntactic) decides which locals cross each `.await`. Those locals make up the step's carried set.
4. **Emit step code.** Step 0 goes into the public entry method; every other step becomes a `match` arm in `__flow_<name>_resume`. The arm starts by reading the call result into the user's `let ... else` or `match`.
5. **Hash the flow's code** (its signature and body) with each step's number into a schema hash, so a continuation can only resume the exact code that created it. Hashing only the step's own code isn't enough: a carried local's type may be inferred in an earlier step.

### Continuation encoding

```rust
#[derive(BorshSerialize, BorshDeserialize)]
pub struct Continuation {
    pub step: u16,
    pub schema: [u8; 8],      // schema hash: the flow's code and this step's number
    pub vars: Vec<Vec<u8>>,   // one Borsh blob per carried local
}
```

Each carried local is a separate Borsh blob, deserialized in the same function body where it is used. rustc therefore infers its type from later use, so flows need **no extra type annotations** except where inference is genuinely ambiguous.

By default the continuation travels in the callback arguments: no storage staking, no cleanup. `#[flow(stored)]` keeps it in contract state keyed by flow id instead, which allows inspection, cancellation and large captured state.

### Reloading `self`

After every `.await`, `self` is freshly loaded by `#[near]` and may have been changed by other transactions in between. An optional lint flags state read before an `.await` and relied on after it without re-validation.

### Feasibility checks

- **Hand-expanded prototype.** A std-only expansion of `withdraw` and a value-returning `deposit` (stand-ins for Borsh, contract state and promise results; receipts modelled as commit-or-revert) compiled on stable Rust and behaved as designed: carried locals deserialized with no type annotations, `let ... else` worked on the resumed result, the refund committed with its step, and a panic after a successful call kept the debit without refunding.
- **near-sdk.** `#[handle_result]` methods panic on `Err`, and a panic reverts the receipt, which is why generated resume methods report failure in a `FlowOutcome` value instead. `env::promise_yield_create` / `promise_yield_resume` exist in near-sdk 5, with a 200-block timeout ([docs](https://docs.near.org/smart-contracts/anatomy/yield-resume)). NEAR's own guidance is to settle failed cross-contract calls rather than panic in callbacks ([docs](https://docs.near.org/smart-contracts/security/cross-contract-calls/callback-panics)), which is the model this design generates.
- **Receipt topology simulation.** A model of NEAR receipt execution (atomic receipts, `promise_then` / `promise_and`, `promise_return` re-routing, static gas plus NEP-264 weights, the protocol's 1 Pgas prepaid gas cap) ran the topology below in 19 scenarios ([`0001-sim/`](0001-sim/)): sequential calls, a revert with refund, a panic after a successful call, a panic inside the `else` branch (the refund is lost, as documented), `.forward()` committing and reverting, `join!` with one revert, a step-0 `Err`, an underfunded transaction, a resume step over its gas bound, a callee out of gas, a callee returning its own promise chain, `.detach()`, a flow awaiting another contract's flow, a plain contract awaiting a flow, two flows racing for one lock, and an injected finalizer failure. Every case gave the caller the expected result, settled every receipt and left no lock held. Re-routed results never needed more than one hop, at any depth.
- **Not yet verified:** real gas costs per host function (the simulation assumes 6 Tgas per finalizer), whether nested `promise_return` behaves the same on a real node at depth N (a near-workspaces test), a real `syn`-based expansion, Borsh round-trips of continuations on wasm, gas figures, the name of the builder type near-sdk generates for an ext trait, whether near-sdk's `#[ext_contract]` accepts `#[result_serializer]` on trait methods, and re-exporting near-sdk's generated module under the user's chosen name (`ext_awaitable` delegates to that builder through its public `with_*` methods and generated methods, so its private fields are never touched). These are the first prototype milestones.

## Receipt topology and failure semantics

**Each step schedules its own next call.** A call is built with near-sdk's generated method, which returns a `Promise`. A `Promise` can't be serialized, so it must be scheduled in the receipt that built it. When a resume step awaits again, it schedules the next call, a resume after it and a finalizer after that, and returns that finalizer with `promise_return`. Each finalizer therefore receives the result of the finalizer below it. When the flow ends, the finalizers unwind one receipt per block, and only the outermost one, attached by the entry method, reports to the caller.

```mermaid
flowchart TB
    E["Entry: step 0<br/>schedules call 1, resume 1, finalize 1"] --> C1["Call 1"]
    C1 --> R1["Resume 1"]
    R1 --> F1["Finalize 1 (outermost)"]
    R1 -. "awaits again: schedules and returns" .-> C2["Call 2"]
    C2 --> R2["Resume 2: last step"]
    R2 --> F2["Finalize 2"]
    F2 -. "FlowOutcome" .-> F1
    F1 --> D["Done: return the value"]
    F1 --> RJ["Failed: __flow_reject<br/>caller sees failure"]
```

The step's outcome travels up as an ordinary successful value:

```rust
#[derive(BorshSerialize, BorshDeserialize)]
enum FlowOutcome {
    Done { value: Vec<u8>, exit: u16 },   // the bytes the caller receives: the encoded return value, or a forwarded call's result
    Failed { error: Vec<u8>, exit: u16 }, // the flow's error, a panic, or a forwarded call that reverted
}
```

`exit` indexes the flow's table of exit locations, used only by debug tracing (see Debug tracing).

- **A resume step** either schedules the next call and returns its promise, or ends the flow: it releases the flow's locks and returns `Done` or `Failed`. It never panics on `Err`, so a refund in an `else` branch commits.
- **A finalizer** reads its own resume step's result. `Failed` there can mean only one thing: that resume step panicked. The finalizer releases the flow's locks and produces `Failed`; otherwise it passes the `FlowOutcome` through unchanged. The outermost finalizer then returns `Done`'s bytes as its own result, or schedules `__flow_reject`.
- **`.forward()`** ends the flow with a tail call: the step releases the flow's locks, schedules the call, then `__flow_wrap` after it, and returns the wrap. The wrap turns a committed result into `Done` with the callee's bytes and a revert into `Failed`. Without it, a forwarded revert would reach a finalizer as `Failed` and be mistaken for a panic in the flow.

The chain of returned promises is one level deep at every point: each finalizer depends directly on the receipt below it, so there is no recursion and no stack that grows with the number of steps. A flow with N sequential awaits takes about 3N + 1 blocks: three receipts per step, then N finalizers unwinding one per block. A failure adds one receipt for `__flow_reject`, and `.forward()` adds one for `__flow_wrap`. The extra latency is accepted: flows rarely make more than three cross-contract calls.

| Situation | Detected by | What happens | Upstream caller sees |
| --- | --- | --- | --- |
| Step 0 returns `Err` or panics | Runtime | The step reverts; nothing external has happened | Failure |
| An awaited call reverts | Resume step | Flow code receives `Err(Reverted)` and handles it, typically in a `let ... else` | Depends on the flow |
| Flow returns `Ok` | Generated exit code | State commits; the flow's locks are released; `Done` unwinds | The value |
| A later step returns `Err` | Generated exit code | State commits (including any refund); locks are released; `Failed` unwinds; then `__flow_reject` panics | Failure |
| A resume step panics | Its finalizer, via `Failed` | The step's changes revert; the finalizer releases the flow's locks; `Failed` unwinds; then reject | Failure |
| A forwarded call commits / reverts | `__flow_wrap` | `Done` with the callee's bytes / `Failed` | The callee's result / failure |
| A finalizer fails | Must not happen | Reserved gas prevents it. If it happens anyway, the finalizer above sees `Failed` and treats it as a panic: locks are released, but the caller is told the flow failed even if it had succeeded. Lock TTL is the backstop | Failure |

The last row is accepted rather than handled with another `FlowOutcome` state: finalizers run only generated code, so a failing finalizer means a bug in near-flow itself.

The rule for flow authors: **never panic on purpose**. Return `Err`, and the framework commits the step and then reports the failure.

## Call results and decode failures

A call result separates the two ways a call can go wrong, because they need opposite handling: **did the callee's receipt revert, or did it commit with a result we can't read?**

```rust
// Outer Err: the callee's receipt reverted, so undoing your own effects is correct.
// Inner Err: the callee committed, but its return value can't be read.
pub type CallResult<T> = Result<Result<T, Unreadable>, Reverted>;

pub struct Reverted;

#[non_exhaustive]
pub enum Unreadable {
    Undecodable { raw: Vec<u8> },  // bytes didn't decode as T
    TooLong(usize),                // result exceeded the length cap
}
```

The pattern you match on says whether the callee committed:

```rust
// ext_pool is declared like ext_ft: #[near_flow::ext(ext_pool)] trait Pool { fn add_liquidity(&mut self, amount: U128) -> U128; }
self.debit(&user, &token, amount.0)?;

let Ok(result) = ext_pool::ext_awaitable(pool.clone()).add_liquidity(amount).await else {
    self.credit(&user, &token, amount.0);                  // reverted: undo
    return Err(DepositError::Reverted);
};
let Ok(shares) = result else {
    return Err(DepositError::Unreadable);                  // committed: keep the debit
};
self.credit_shares(&user, shares);
Ok(shares)
```

Or, to see all three outcomes together:

```rust
match ext_pool::ext_awaitable(pool.clone()).add_liquidity(amount).await {
    Ok(Ok(shares)) => { self.credit_shares(&user, shares); Ok(shares) }
    Ok(Err(_unreadable)) => Err(DepositError::Unreadable),
    Err(Reverted) => { self.credit(&user, &token, amount.0); Err(DepositError::Reverted) }
}
```

**`()` is decoded like any other type.** Every call resolves to the same shape, including calls declared to return nothing. An empty result (what near-sdk produces for a method returning `()`) or JSON `null` decodes to `()`. Anything else is `Unreadable::Undecodable`: the callee committed, but its interface doesn't match the declaration. When only the revert matters, match `Ok(_)`:

```rust
let Ok(_) = ext_ft::ext_awaitable(token.clone()).ft_transfer(user.clone(), amount, None).deposit(ONE_YOCTO).await else {
    self.credit(&user, &token, amount.0);                  // reverted: refund
    return Err(WithdrawError::TransferFailed);
};

// Strict, when an unexpected return value should be reported:
match ext_ft::ext_awaitable(token).ft_transfer(user, amount, None).deposit(ONE_YOCTO).await {
    Ok(Ok(())) => { /* as expected */ }
    Ok(Err(unexpected)) => { log!("interface mismatch: {unexpected:?}"); /* still committed: keep the debit */ }
    Err(Reverted) => { /* refund */ }
}
```

An empty result proves nothing about what the callee did: a dishonest contract can return nothing without transferring. The strict check catches interface mismatches, as `Unreadable` does for every other type.

**What existing code does.** The reference fungible-token resolver in `near-contract-standards` (`internal_ft_resolve_transfer`) treats a failed promise and an undeserializable `U128` the same way: both fall back to "the whole amount is unused". The refund is then capped at the transferred amount and at what the receiver still holds ([source](https://github.com/near/near-sdk-rs/blob/master/near-contract-standards/src/fungible_token/core_impl.rs)). NEAR's docs show the same hand-rolled `if let Ok(..) = serde_json::from_slice(..)` pattern, and note that `#[callback_unwrap]` panics if the value can't be cast ([docs](https://docs.near.org/ko/sdk/rust/cross-contract/callbacks)). Recent near-sdk versions add `PromiseError::TooLong` for results over the length limit ([near-sdk 5.25 source](https://docs.rs/crate/near-sdk/5.25.0/source/src/types/vm_types.rs)).

**Why not merge them.** The FT resolver gets away with it because its compensation is self-limiting. In general, treating an unreadable result as a revert would undo an effect the callee already made, for example refunding a withdrawal after the tokens had left.

**Rules:**

- **Decide compensation on the outer layer only:** `Ok(_)` versus `Err(Reverted)`. Matching `Ok(Ok(..))` in a refund-or-not decision would refund an effect that committed with an unexpected return value, paying twice.
- `?` on the outer layer leaves a `Result<T, Unreadable>`, which is `#[must_use]`, so a bare `call.await?;` warns. Write `let _ = call.await?;` to ignore the return value deliberately.
- near-flow ships no `From<Unreadable>` impls. A second `?` on the inner layer compiles only if the flow's error type implements `From<Unreadable>`, which is a deliberate, visible choice made once.
- Results are read with a length cap (`promise_result_checked`; 16 KiB by default, see Result length cap), surfacing `Unreadable::TooLong` instead of running out of gas on a huge payload.
- `.raw()` / `.returns_raw()` skip decoding; only `Unreadable::TooLong` can occur.
- **Interop with near-sdk.** Decoding goes through near-sdk's `PromiseResult` / `promise_result_checked`, and `Unreadable::TooLong` wraps near-sdk's `PromiseError::TooLong`. Conversions between `Reverted` / `Unreadable` and `PromiseError` keep existing callback code working. `PromiseError` itself can't replace the nested result: it puts a revert (`Failed`) and a committed-but-too-long result in one flat enum, which is the ambiguity this design removes.

## Compensation and locks

Message passing between steps is implicit: any local that lives across an `.await` travels in the continuation. Compensation is ordinary Rust in the branch that handles a call's result. near-flow adds no type, trait or handler for it.

### Why a branch directly on the `.await` is enough

The refund in a `let ... else` runs in the same receipt as the resume step and returns immediately, so nothing else runs before the step commits. On the success path there is nothing to undo.

| What happens | Result |
| --- | --- |
| Transfer succeeds, flow finishes | Debit kept |
| Transfer reverts | The `else` branch refunds and returns; the refund commits with the step |
| Transfer succeeds, later code panics | The step reverts; the debit stands, which is correct because the tokens really left |
| A call commits but its result is `Unreadable` (including an unexpected value from a call declared to return nothing) | Treated like success for compensation: the flow matches `Ok(_)` on the outer layer, and the effect stands |

The remaining exposure is a panic inside the `else` branch itself, or in the generated prologue that restores carried locals. Reserved gas and the upfront budget check cover the prologue; the branch should stay small.

**Placement matters.** Code placed between an `.await` and the branch that handles its result reopens the window: if it panics after a revert, the refund never runs. Handle the result first. (A lint for this is an open question.)

**`?` on a call means "nothing to undo".** If an earlier step changed state that must be reversed when the call reverts, write the branch, as you would in synchronous Rust. Forgetting it is not caught by the type system; in exchange, nothing happens that the function body doesn't show.

### Multi-step compensation

If call A succeeds and a later call B reverts, undoing A may itself need a cross-contract call. B's `else` branch can start it with `.detach()`, but nothing confirms that the compensating call succeeds. This is inherent to sagas; flows that need confirmation should `.await` the compensating call and handle its result like any other.

### Locks

*Removed by [ADR 0009](0009-no-locks.md): flows move what they work on out of shared state instead.*

`Locks<K>` covers steps that need exclusive access across an `.await`, such as a pool being rebalanced: `self.pool_locks.acquire(&k)?` records the current flow id as the holder. Locks are released when the flow ends: by generated exit code on `Ok`, `Err` or `.forward()`, and by the finalizer when a step panics. A forwarded call therefore runs without the flow's locks; use `.await` if it needs them. Because locks are keyed by flow id in storage, release needs no type information and no handle in the flow's locals; `release(&k)` is available to free one early. Lock state lives in storage so other transactions can see it, which means storage staking applies; locks record `created_at` and accept an optional `expires_after` as a recovery backstop.

## Gas

A flow checks up front that it has enough gas for its most expensive path, before it changes any state. Three mechanisms make that possible.

[ADR 0002](0002-gas-never-underestimates.md) amends this section: estimates may overshoot but must never silently undershoot.

1. **Gas weights by default (NEP-264).** Every call and every resume gets a static minimum plus a weight, so unused gas is shared out automatically. `.gas(min)` and `.gas_weight(w)` are overrides, not requirements.
2. **Gas lockfile.** `cargo near-flow profile` runs the flows in sandbox tests and records, per step, the worst observed usage plus a margin in `flow-gas.lock`, stored next to the crate's `Cargo.toml` (see below). Real usage varies between runs, so the file holds bounds, not exact figures. The macro reads it at compile time; CI fails if a measured step exceeds its locked bound. Steps with no entry fall back to conservative defaults and produce a warning.
3. **Upfront budget check.** From the step graph and the lockfile, the macro computes the cost of the most expensive path, finalizers included. The entry method checks `prepaid_gas >= critical_path` before any side effect, so an underfunded transaction fails at once, not four receipts in with a lock held. Each resume step's reservation covers decoding a result at its length cap.

**Tracing is profiled.** Lockfile bounds are measured with the `trace` feature on, so they hold whether or not a deployment traces (see Debug tracing).

**Finalizer gas is reserved, not weighted.** Each finalizer gets a fixed amount counted on every path, so it can never be starved by a greedy step.

**Depth.** Every finalizer stays pending until the flow ends, and each holds its reserved gas, so the prepaid gas a flow needs grows linearly with its number of sequential awaits. In the simulation, with 5 Tgas per call and a 1 Tgas resume bound, a flow needs about 3.5 + 16·N Tgas, which allows N = 62 under the protocol's 1 Pgas `max_total_prepaid_gas` (raised from 300 Tgas, which allowed N = 18, in protocol version 83). Lockfile-measured bounds are lower: in the examples, a call, its resume and its finalizer each take about 2 Tgas with margin, plus 1 Tgas for each of the three receipts, about 9 Tgas per await, so about 100 sequential awaits fit. The macro rejects at compile time any flow whose most expensive path exceeds that limit, rather than leaving every call to it to fail the upfront check.

**Loops.** A loop containing `.await` has no computable budget without a bound, so it requires `#[max_iterations(N)]` or it won't compile, and the budget covers `N` iterations. A step's reservation must then depend on how many iterations remain: a fixed reservation assuming `N` at every step would reserve the remaining iterations again at each one, growing quadratically. Each loop carries an iteration counter in the continuation, and a step inside a loop reserves the rest of its iteration, plus the remaining iterations times one iteration's cost, plus what follows the loop; nested loops apply this per enclosing loop, an outer iteration's cost including `N` inner iterations. The macro emits the constant parts; the runtime multiplies.

**Lockfile location.** One `flow-gas.lock` per contract crate, beside its `Cargo.toml`, not one per workspace:

- It describes one contract's compiled Wasm and storage layout, so it belongs with that crate.
- `cargo package` only includes files inside the crate directory. A workspace-level file would be missing when the crate is published, and the build would lose its gas bounds.
- Cross-contract costs don't need sharing: profiling runs the callees in the sandbox, so each call site's observed cost is recorded in the caller's own lockfile.
- Per-crate files avoid merge conflicts between teams working on different contracts.

## Upgrades, testing and observability

### Upgrades with flows in flight

A NEAR account runs one version of its code at a time, so a flow in flight during an upgrade would resume on code it didn't start on. Durable-execution systems avoid this by keeping each run on the code it started with and retiring old code once its runs finish (Temporal's pinned workflows, Restate's immutable deployments, Azure Durable Functions' side-by-side deployments); migrating or patching in-flight runs is the costly fallback, kept for long-running workflows. On NEAR, keeping a run on its code means draining before the deploy. Flows wait only a few blocks between steps, so a drain takes seconds.

- **Strict detection.** Each continuation carries its step's schema hash, a hash of the whole flow's code and the step's number (a carried local's type may be inferred in an earlier step, so the step's own code isn't enough). A resume with any other hash panics; the finalizer releases the flow's locks and the caller sees a failure. A continuation therefore never runs code other than the code that created it. Any compensation in that step doesn't run either, which is why upgrades drain first. The hash doesn't include `type_name`s, so upgrading the compiler alone rejects nothing.
- **Draining.** near-flow records each flow in flight in contract storage, with the block height of its latest step, and removes it when the outermost finalizer runs. `near_flow::drain::start()` stops new flows from starting: entry methods reject before doing anything, and methods that aren't flows are unaffected. `near_flow::drain::is_complete(stale_after_blocks)` says whether no flow has made progress within `stale_after_blocks`; `near_flow::drain::in_flight()` lists what is still recorded; `near_flow::drain::stop()` lets flows start again. The threshold must exceed the longest wait between two steps; yield waits up to 200 blocks, so the default is 500. near-flow doesn't decide who may drain: the contract exposes these in its own admin methods.
- **Stuck flows.** Every step is followed by a finalizer that removes the flow's record when the flow ends, so a flow with no progress within the threshold means a receipt near-flow scheduled never ran. That is almost always a bug: in near-flow (a finalizer reservation too small) or in the contract (hand-edited gas bounds, say); extreme network congestion is the rare exception. Such a flow ages out of `is_complete` rather than blocking every future drain, but it may still hold locks. `near_flow::drain::stuck(stale_after_blocks)` lists these flows, and `near_flow::drain::abandon(flow_id, stale_after_blocks)` removes one's record and releases its locks, logging the flow and its last step's block height. It refuses a flow that made progress within the threshold. Each resume step checks that its flow's record still exists, so a receipt arriving after its flow was abandoned can't continue it. Abandoning is recovery after investigating the bug, not a routine step.
- **The upgrade procedure** is: start a drain, poll until it is complete, deploy, stop the drain. Requests that arrive meanwhile fail with a message to retry.
- **Long waits.** `flow::signal` and `#[flow(stored)]` (v0.3) can keep a flow waiting for minutes or indefinitely, beyond what a drain can wait for. Versioning for them is decided with v0.3.

### Testing

Flows are explicit state machines, so they can be driven off-chain with full control over ordering:

```rust
let mut t = FlowTester::new(contract);

let run = t.start(|c| c.withdraw(tok, U128(100)));
t.interleave(|c| c.withdraw(tok, U128(100)));       // concurrent tx between steps
run.resolve(0, Err(Reverted));
assert_eq!(t.contract().balance_of(&user), 100);     // the else branch refunded the user

let run = t.start(|c| c.withdraw(tok, U128(100)));
run.resolve(0, Ok(()));
t.panic_next_step();                                  // a bug after a successful transfer
assert_eq!(t.contract().balance_of(&user), 0);       // the debit stands: no double refund
```

Deterministic interleaving tests are close to impossible with near-sdk today, and may be the largest practical win of this design.

### Observability

Each flow emits NEP-297 events with a flow id: `flow_started`, `flow_step` (step and outcome), `flow_failed` (returned `Err`, or panicked) and `flow_completed`. Indexers can then reconstruct any flow from its events.

### Debug tracing

With the `trace` feature on, every receipt near-flow generates writes one plain-text log line saying where in the source the flow is. These lines are for people debugging a transaction, not for indexers: the NEP-297 events above are the machine-readable channel, and the trace format is not a stable interface.

```
near-flow: withdraw 4XqTm2…9bFz: started at src/lib.rs:54, 30.0 Tgas
near-flow: withdraw 4XqTm2…9bFz: step 1 at src/lib.rs:61, ft.near ft_transfer reverted, 14.1 Tgas
near-flow: withdraw 4XqTm2…9bFz: failed: Err at src/lib.rs:64
```

(The flow id is shortened here; the line carries it in full, so an explorer search finds every receipt of the flow.)

| Receipt | Line |
| --- | --- |
| Entry | The flow's source location and the prepaid gas |
| Resume | The `.await` it resumed from, the callee and method, whether the call committed, reverted or is unreadable, and the prepaid gas |
| Inner finalizer | Nothing when it passes the outcome up; "step k panicked" when it catches a panic |
| Outermost finalizer | The exit point: `Ok` or `Err` at a source location, or the step that panicked |
| `__flow_wrap`, `__flow_reject` | Whether the forwarded call committed; the flow's failure |

**Source locations.** The macro sees every `.await`, `return`, `?` and tail expression in a flow body and writes their locations into the generated code as string literals, from `proc_macro::Span::file`, `line` and `column` (stable since Rust 1.88). Nothing is formatted at run time beyond the values that change. `FlowOutcome::Done` and `Failed` carry an exit index into the flow's table of exit locations, so the outermost finalizer can name the line a flow ended on. Panics locate themselves: near-sdk's panic hook passes the standard panic message, which includes the file and line, to the runtime. `require!` and `env::panic_str` carry no location; the finalizer's line still names the step.

**Logged first.** A receipt may write at most 100 log lines and 16 KiB of logs in total; past either limit the receipt fails ([parameters](https://docs.rs/crate/near-parameters/0.34.3/source/res/runtime_configs/parameters.yaml)). Each trace line is written before any user code runs and is capped at 512 bytes, so it can never be the line that crosses a limit; it only takes one of the 100. Finalizers, `__flow_wrap`, `__flow_reject` and `__flow_note` run no user code.

**Notes.** Some facts are only known after a step's code has run: a loop reaching its bound, say. Logging them there could make that line the one that crosses a limit, so a trace build could fail where a plain build succeeds. They are **notes** instead, and travel to the next receipt that runs no user code:
- when the step schedules a next step, in the continuation, appended to the next resume's first line (still one line, still capped);
- when the flow ends in this step, in a detached `__flow_note` receipt, whose only line is the note. Its failure would revert nothing of the flow, and it can't fail: its line is its first, and its gas is in the budget.

The note receipt's gas is reserved on every path that ends a flow with bounded loops, in **every** build, as tracing is profiled: whether a deployment traces never changes whether a flow fits its budget. Plain builds never create the receipt for trace notes, and the gas is refunded; [ADR 0002](0002-gas-never-underestimates.md) amends this for its near-reservation reports (E). `__flow_note` is general: any later trace output known only after user code goes the same way.

**Not logged:** carried locals, call results and error values. They are unbounded in size and would need `Debug` on every type. `FlowTester` prints a full trace off-chain instead, with values, at no gas cost; the rejection message carries the error as before, capped in length.

**Cost.** Logging is charged per line and per byte, including UTF-8 decoding: about 0.04 Tgas for a 120-byte line, or 1–4% of a typical step. A three-step flow writes about seven lines, roughly 0.3 Tgas.

**Turning it on.** `trace` is a feature of the near-flow crate, off by default. Because enabling it only adds code, feature unification can't surprise anyone: if any crate in the build enables it, it is on. A contract exposes it as its own feature:

```toml
[features]
trace = ["near-flow/trace"]
```

```sh
cargo near build non-reproducible-wasm --features trace
```

The generated code checks `near_flow::__private::TRACE`, a constant defined in the near-flow crate as `cfg!(feature = "trace")`. The check must live there: generated code is compiled in the user's crate, where `#[cfg(feature = "trace")]` would test the user's features. With the feature off the constant is `false`, and the compiler removes the logging code and its strings.

Features are part of the build command, so a reproducible-build variant that passes `--features trace` is recorded in the contract's NEP-330 metadata and verified like any other build.

Rules:

1. **Libraries never enable `trace`.** Only the contract crate does. A dependency that enabled it would force tracing on for every contract using it. This is a convention, as for the `log` crate's global level features; Cargo does not enforce it.
2. **Gas profiling always enables `trace`.** `cargo near-flow profile` builds with the feature on, so `flow-gas.lock` bounds are safe whether or not a deployment traces.
3. **The documentation recommends it.** Developers should get traces on testnet without having to discover the option; whether to trace on mainnet is the contract owner's choice.

A per-impl `#[near_flow::flow(trace = false)]` can be added later without breaking anything. It isn't needed in v1: every flow of a contract compiles in that contract's crate, including flows generated by a library's macros, so a per-crate setting would mean per contract. Logs written by other contracts already appear under those contracts' accounts.

## Alternatives, open questions and rollout

### Alternatives considered

| Alternative | Why rejected |
| --- | --- |
| Replay execution (Temporal / Durable Functions style): rerun the real `async fn` from the start with a log of earlier results | State writes from earlier steps run again; gas grows quadratically with step count; needs strict determinism |
| Real Rust `Future`s with a custom executor | Compiler-generated futures hold references and are pinned in memory; they can't be serialized |
| Combinators with closures (`.then_map(\|r\| ...)`) | Closures can't be serialized either; this collapses back to today's named callbacks |
| A clean-room SDK replacing `near-sdk` | Unnecessary: macro ordering lets near-flow emit plain near-sdk methods |
| The finalizer schedules the next step, from call descriptors (receiver, method, args, deposit, gas) returned by the resume step | near-flow would have to reimplement near-sdk's argument encoding for every call, and `.returns::<R>()` couldn't work: it wraps a `Promise` that near-sdk has already built, which can't be turned back into a descriptor |
| Linking steps with yield/resume (`promise_yield_create`) | A yielded receipt times out after 200 blocks, and every step would need an extra transaction or relayer to resume it |
| Optional finalizer | Rejected: a panicking step could leave locks held permanently and the caller without a failure, and NEAR gas is cheap |
| A new keyword such as `.await_receipt` | `.await` is already a keyword with full editor support and no other meaning in contracts |
| Balance primitives in the crate (a Debit/Ledger type, or pending-balance escrow records) | Outside the mandate of a control-flow crate; contracts write their own balance logic in ordinary flow code |
| `Baton<T>`: a must-use message wrapper, enforced by a compile-time `Drop` trick | Message passing is already implicit across `.await`. The trick gives late, misplaced errors and requires `panic = "abort"` |
| `Compensate` + `Guard<T>`: compensation declared on a type, run automatically by outcome (kept on `Ok`, undone on `Err` or panic) | Behaviour that doesn't appear in the function's control flow. Worse, "undo on panic" is wrong after a successful call: if the transfer succeeded and a later step panicked, the finalizer would refund tokens that already left. A `#[guarded]` attribute variant inherits the same problems |
| A per-call `.on_revert(\|this\| ...)` handler, run in its own receipt | Correct, but puts compensation in a closure instead of normal control flow and costs an extra receipt. A `let ... else` directly on the `.await` gives the same guarantee |
| Compensation in both the `Err` branch and a separate panic handler | Writes the same undo twice |
| A flat `CallError` enum plus a lint for `Undecodable` arms | A proc macro can't see what needs undoing, so the lint fires in flows with nothing to compensate; on stable it can only warn via a `#[deprecated]` workaround. Nesting the result encodes the distinction in types instead |
| `impl !Drop` or `#[must_use]` alone for must-use enforcement | Negative impls are nightly-only and don't prevent dropping; `#[must_use]` only catches immediate discards |
| A standalone near-flow interface macro that doesn't use `#[ext_contract]` | Loses near-sdk's untyped builder (or needs a second declaration) and reimplements argument encoding. `#[near_flow::ext]` wraps `#[ext_contract]` instead |
| `#[near_flow::awaitable]` stacked on `#[ext_contract]`, with an `.awaitable()` step on near-sdk's builder | An extra step on every call to an interface already known to be typed. `ext_awaitable(..)` gives the typed builder directly |
| A per-type maximum result length (a `MaxResultLen` trait with a derive) | Most result types contain strings or collections and have no bound; JSON escaping makes even simple bounds fiddly; it needs impls for every primitive and third-party type. A static default with overrides is simpler |
| A result length cap derived from the remaining gas | Whether a result decodes would depend on how much gas the caller attached |
| A generic result format (`.returns_as::<R, F>()` with a `ResultFormat` trait) | Over-general: nearly all NEAR data is JSON or Borsh. `.returns`, `.returns_borsh` and `.returns_raw` cover it |
| An ABI-parsing macro (`near_flow::typed_abi!("abi.json")`) | Not planned for now. `.returns::<R>()` already works on traits generated by near-sdk-abi |
| `.typed()` / `.awaitable()` in the middle of the chain (after `with_attached_deposit`, before the method) | Reads out of order: configure, convert, then pick the method. The typed entry point comes first and configuration follows the method |
| `.awaitable()` at the end of the chain (after the method) | Not possible with types: near-sdk's generated method has already returned an untyped `Promise`. `.returns::<R>()` is the end-of-chain form, with an explicit type |
| Awaiting a plain `Promise` with the result type inferred from use | No compile-time check against the trait's declared type; Borsh results would need annotations |
| Collapsing calls declared to return `()` into `Result<(), Reverted>` | Hides interface mismatches (a callee returning a value where none was declared) and adds a special case to every result description. With one shape, `Ok(_)` already says "committed, return value ignored" |
| Debug tracing on by default, turned off with `default-features = false` | Feature unification re-enables it as soon as any dependency uses near-flow with default features |
| A non-additive `trace-off` feature, set only by the contract crate (as `log`'s level features are) | Works, but goes against Cargo's rule that features are additive. An opt-in `trace` feature gives the same control without that |
| Turning tracing off with `RUSTFLAGS="--cfg …"` | cargo-near controls the build's rustflags and unsets `CARGO_ENCODED_RUSTFLAGS`; `rustflags` in `.cargo/config.toml` are ignored when `RUSTFLAGS` is set |
| A build-time environment variable (`NEAR_FLOW_TRACE`, with per-crate overrides) | Works on stable if the macro emits `option_env!` so Cargo tracks it, but reproducible builds only see variables listed in `passed_env`, and the setting isn't visible in `Cargo.toml`. Per-crate control would mean per contract anyway |
| A tracing switch in contract state | Each receipt would pay a storage read, which costs more than the log line |
| A new call builder replacing `near_sdk::Promise` | Unnecessary: `Call<R>` wraps `Promise` and converts back, so existing promise code keeps working |
| Keeping old steps with `#[flow(legacy = "<hash>")]` | The developer maintains a copy of every changed flow until its old continuations are gone, for windows of seconds that a drain covers |
| Migrating in-flight continuations to new code | Migrations are hard to write and test, and only needed when a contract can't drain for a few seconds, which anyone able to upgrade it can do |
| Recording deployed hashes in the lockfile | near-flow never sees deployments; with strict detection and draining, nothing needs to know which hashes were deployed |
| Hashing carried locals and the step number (the original design) | Adding or removing an `.await` renumbers later steps; an old continuation could then resume a different step that captures the same locals |
| An in-flight counter for drains | One finalizer that never runs leaves it above zero forever, blocking every later drain; per-flow records with block heights age out |
| Queueing requests during a drain behind a yield | The resumed callback is a receipt from the contract to itself, so flow code would see the contract rather than the caller as predecessor; it would run the new code with arguments encoded for the old method; a deposit needs refunding on timeout |
| `#[flow(max_iterations = N)]` on the flow (the original design) | Ambiguous as soon as a flow has two loops, or one inside another |
| `for .. { } else { }` for too many items | Not valid Rust: syn can't parse it, rustfmt refuses the file and rust-analyzer reports errors. It also mixes a gas bound with control flow and has no analog for `while` and `loop` |
| A policy for what happens past the bound (`on_overrun = fail \| break`) | Each loop kind then needs its own answer to when iteration `N + 1` "starts": a `while` condition with side effects either runs and loses its item or isn't run and turns an exact-`N` loop into an overrun; `for` has to collect `N + 1` items; `fail` commits the iterations that ran and then fails the flow. Stopping at the bound is one rule for every loop, and refusing or reporting is ordinary code before or after the loop |
| An up-front `reject` policy for `for` loops | Makes `for` behave unlike other loops; a length check before the loop is one line of ordinary code |
| Panicking at the bound | Reverts the whole step, including iteration `N`'s work after its `.await` (state updated after a transfer that really happened) |
| Arbitrary handler code in the attribute | Puts control flow inside a gas setting; code after the loop is ordinary code |
| `Option<T>` as a bounded `loop`'s value, `None` at the bound | The only place an attribute would change a type; a variable assigned before `break` says the same thing |
| `join_all::<N, _>`, sending none past `N` and resolving each as `Reverted` | A second meaning for a bound, unlike the loops', and extra state in every continuation; `join_all` also suggests every call is sent |
| A `join_at_most!(N, calls)` macro, or an iterator method `calls.join_at_most::<N>()` | The macro hides that `N` must be a constant; the method is hard to find and looks like an ordinary iterator adaptor (itertools' `join` makes strings) |
| Fixed reservations in loops, assuming all `N` iterations remain | Each step reserves the remaining iterations again, so the budget grows quadratically |

### Open questions

- [ ] Confirm whether near-sdk's `#[callback_result]` returns `Err` or panics on a decode failure, to document the behavioural difference.
- [ ] How should `flow::signal` authorize the resuming caller: a capability passed to the resumer, or a plain access check in user code?
- [ ] Should the reload-`self` lint be on by default, and how noisy is it on real contracts?
- [ ] Should the macro flag code placed between an `.await` and the branch that handles its result?
- [ ] How should flows that wait for long periods (`flow::signal`, `#[flow(stored)]`) survive upgrades? Version branching within one flow, as in Temporal's patches and Azure's orchestration versions, is the leading candidate.
- [ ] Does the protocol charge for copying a promise result into a register before near-sdk checks its length? If so, the cap bounds decoding cost but not copying cost, and reservations must cover a result at the protocol's `max_length_returned_data`.

### Decided

- **Finalizer after every step; each step schedules its own next call; finalizers unwind.** Only the outermost finalizer reports to the caller, through a two-variant `FlowOutcome`. `.forward()` goes through `__flow_wrap`. The extra receipts are accepted; most flows make three or fewer cross-contract calls.
- **A failing finalizer is not handled specially.** The finalizer above treats it as a panic, which is safe (locks are released) but may report a succeeded flow as failed. It can only happen through a bug in near-flow.
- **Flows over the protocol's prepaid gas limit (1 Pgas) don't compile.**
- **Implicit message passing; compensation is ordinary code.** Carried locals carry messages between steps. Undo work goes in a `let ... else` or `match` directly on the `.await`; near-flow has no compensation primitive.
- **One gas lockfile per contract crate**, beside its `Cargo.toml` (see Gas).
- **Typed calls.** `#[near_flow::ext(..)]` wraps `#[ext_contract]`; `ext_<module>::ext_awaitable(..)` is the typed entry point, following near-sdk's `ext_*` naming; deposit and gas are set after the method. Untyped promises use `.returns::<R>()` (JSON), `.returns_borsh::<R>()` or `.returns_raw()`; `.raw()` skips decoding on typed calls.
- **Result length cap.** A static 16 KiB default, overridable per contract, per interface method and per call.
- **Debug tracing.** One log line per generated receipt, written before user code, behind an opt-in `trace` feature that only the contract crate enables; gas is profiled with it on.
- **Bounded loops.** `#[max_iterations(N)]` on each loop containing `.await`: the loop runs at most `N` times, for every kind of loop, and a bounded loop has no value. Reservations inside loops depend on the remaining iterations. Nested loops are supported. `join_at_most::<N, _>(calls)` (at most 128 receipts) runs the first `N` calls in parallel.
- **Upgrades drain flows; no legacy steps, migrations or deployment tracking.** A continuation resumes only the code that created it. Upgrading means starting a drain, waiting until no flow has made progress within a staleness threshold (500 blocks by default, configurable per contract), deploying and stopping the drain; new flows are rejected meanwhile. A flow stuck past the threshold indicates a bug; it can be abandoned, which releases its locks and stops it for good. near-flow provides only these primitives and doesn't record deployments.
- **Nested call results, one shape for every type.** `Result<Result<T, Unreadable>, Reverted>`, including `T = ()`, which decodes strictly (empty or `null`). The outer layer says whether the callee committed; compensation decisions match only that layer.

### Rollout

1. **v0.1:** `#[near_flow::ext]` with `ext_awaitable`, `.returns` / `.returns_borsh` / `.returns_raw` / `.raw()`, the result length cap and its overrides, `Call<R>` wrapping `Promise`, `#[flow]` with `.await` in straight-line code, `if`/`match`, `let ... else` and `match` on call results, finalizer, debug tracing, `Reverted` / `Unreadable` call results, `Locks`, `FlowTester`.
2. **v0.2:** `join!`, `.forward()`, the gas lockfile and upfront budget check, strict schema hashes and upgrade drains.
3. **v0.3:** bounded loops and `join_at_most`, `flow::signal`, `#[flow(stored)]`, events.
4. Port one production contract flow (for example a withdraw path) and compare gas, latency and line count with the current callback version.
