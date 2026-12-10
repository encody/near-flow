# How near-flow works

This document explains how near-flow is implemented: what the macros generate, how a flow
becomes continuations, what the runtime does with them, and which invariants keep it all
correct. It is written for a reader who knows compilers, type systems and distributed
systems at the level of a computer science degree, but has not read the code. The ADRs in
[`adr/`](adr/) record *why* each decision was made; this document describes *what* the
code does and *why it is correct*.

Contents:

1. [The problem](#1-the-problem)
2. [The pipeline](#2-the-pipeline)
3. [From a flow to continuations](#3-from-a-flow-to-continuations)
4. [Environments: liveness, stashing and types](#4-environments-liveness-stashing-and-types)
5. [Evaluation order: hoisting an `.await`](#5-evaluation-order-hoisting-an-await)
6. [Loops](#6-loops)
7. [The runtime protocol](#7-the-runtime-protocol)
8. [Gas](#8-gas)
9. [Invariants](#9-invariants)
10. [Known limits](#10-known-limits)
11. [Where things are tested](#11-where-things-are-tested)

## 1. The problem

A NEAR contract runs in *receipts*. A receipt executes one method of one contract
atomically: it commits all of its state changes, or, if it panics, none of them. A
cross-contract call is not a function call. It creates a new receipt that runs later,
perhaps on another shard, and its result reaches the caller only as the input of yet
another receipt, a *callback*, scheduled with `promise.then(callback)`. Nothing in memory
survives between receipts: the callback starts from scratch and sees only its arguments,
the call results and the contract's storage.

So a method that "calls another contract and then continues" has to be split by hand at
each call, with every value it still needs serialized into the callback's arguments. near-flow
lets you write that method as a Rust `async fn`, with `.await` at each call, and does the
splitting for you:

```rust
#[near_flow::flow]
#[near]
impl Exchange {
    pub async fn swap(&mut self, token: AccountId, amount: U128) -> Result<U128, String> {
        self.debit(amount)?;
        let Ok(Ok(())) = ext_ft::ext_awaitable(token.clone()).ft_transfer(..).await else {
            self.credit(amount); // compensate
            return Err("transfer failed".into());
        };
        Ok(amount)
    }
}
```

Technically this is a **continuation-passing-style (CPS) transformation** followed by
**defunctionalization** and **closure conversion**. The continuation of each `.await` (the
rest of the function) becomes a numbered *step*. The values it needs become an
explicit, serialized *environment*. The blockchain itself serves as the trampoline that
calls the next step.

## 2. The pipeline

`#[near_flow::flow]` goes on an `impl` block. For each `async fn` in it,
`near-flow-macros/src/flows.rs` (`expand_flow`) does the following:

| Phase | Where | What it does |
|---|---|---|
| Signature | `analyze_sig` | Takes the parameters (they must be owned), the success and error types, and the `#[flow(unbounded)]` parameters |
| Checks | `analysis::check_forbidden` | Rejects `.await` where it can't be lowered: in closures, `async` blocks, loop conditions, match guards, the right side of `&&`/`\|\|` |
| Items | `take_items` | Moves nested `fn`/`struct`/`use` items out of the body, so every step can see them. Two items with one name are refused |
| Lowering | `lower.rs` | The CPS transformation (§3–§6): segments, environments, loop structure, the step graph |
| Gas | `gas.rs` | The gas plan for each receipt, from the step graph and `flow-gas.lock` (§8) |
| Emission | `expand_flow` | Generated items (below) |

The generated items, for a flow `f`:

- **`f`**, the public entry method. It runs step 0 and either returns a value or schedules
  the first call.
- **`__flow_f_resume`**, a `#[private]` method. It runs the step that follows an `.await`.
  Its argument is a `Continuation`.
- **`__flow_f_finalize`**, a `#[private]` method that runs after each resume. It turns a
  panicking step into an ordinary failure and passes the flow's outcome up (§7).
- **`__flow_f_step`**, the step function: one `match` over all of the flow's segments (§3).
- **`__FLOW_F_META`**, a `FlowMeta` constant: the flow's name, its per-step gas, its schema
  hashes, and the source locations for the trace.
- Constants and functions for the gas plan, and compile-time checks (for example: the
  budget is under the protocol's 1 Pgas prepaid gas cap, and the flow has been profiled).

The runtime support lives in `near-flow/src/__private.rs`. Locks are in `locks.rs` and
draining in `drain.rs`.

## 3. From a flow to continuations

### 3.1 Segments and the step function

The lowering splits the body into **segments**: maximal runs of code that execute in one
receipt without crossing an `.await` or a branch merge. Each segment gets a number. Segment
0 is the start of the flow. All segments become the arms of a single `match` inside a
single function, wrapped in a loop:

```rust
fn __flow_f_step(this, params, cont: Continuation, results: Vec<RawResult>) -> Exit<R> {
    begin_step(&META, &cont);
    let __flow_w3 = Witness::new();            // one per carried local (§4.3)
    ...
    let mut __flow_cont = cont;
    '__flow_loop: loop {
        let Continuation { step, schema, vars, .. } = take(&mut __flow_cont);
        let mut vars = vars.into_iter();
        match step {
            0 => { /* segment 0 */ }
            1 => { /* segment 1 */ }
            ...
            _ => panic_str("near-flow: unknown step"),
        }
    }
}
```

Every segment ends with a **terminator**, one of four kinds:

| Terminator | Generated code | Meaning |
|---|---|---|
| Await | `return META.await_exit(next, layout, vars, ..)` | The receipt ends. The call is scheduled, and segment `next` runs in a later receipt |
| Join | `__flow_cont = Continuation { step: label, vars, .. }; continue '__flow_loop` | Jump to segment `label` *in the same receipt* |
| Return | `return returning(value, exit)` | The flow ends with a value |
| Forward | `return forwarding(call, exit)` | The flow ends with a tail call: the caller gets that call's result |

The loop is a **trampoline**. A jump within a receipt is a `continue`. A jump across a
receipt is a `return` that leaves it to the blockchain to call the step function again.
Both kinds of jump carry the same thing, a `Continuation`: the number of the segment to
run, plus its environment. This is defunctionalization in the textbook sense. The
continuation closures `λx. rest-of-flow` become one data type: a tag (`step: u16`) plus
the free variables (`vars`). `__flow_f_step` is its `apply` function. A defunctionalized
continuation is plain data, so it can be Borsh-encoded into a receipt's arguments. A Rust
closure or `Future` cannot.

Why one function, and not one function per segment? Type inference. A local's type is
often inferred from how it is used, which may be several segments later. One function body
lets rustc unify those uses (§4.3).

### 3.2 The lowering function

The lowering is a recursive function over statement lists,
`lower_block(stmts, scope, k, live_out)` in `lower.rs`. Its argument `k` is the
*syntactic continuation*: what to do with the block's value when the block completes. It
has two forms (`enum Cont`):

- `Tail`: the block's value is the flow's return value.
- `Join { label, bind, inputs }`: bind the value to the pattern `bind`, stash the locals
  `inputs`, and jump to segment `label`.

`lower_block` scans the statements and handles the first one that matters:

1. A statement without `.await` is emitted as it is. Its rewriting is limited to `return`,
   `?` and `self` (§3.4).
2. A statement with an `.await` that is evaluated *unconditionally* (`let x = call.await?;`,
   `foo(a, call.await)`) is an **await boundary**. The awaited expression is hoisted out
   (§5), the current segment ends with an Await terminator, and the rest of the block
   (with the hoisted expression replaced by a placeholder local) is lowered into the new
   segment.
3. A statement whose `.await`s sit inside branches (`if`, `match`, a block) is a **split**:
   `let v = if c { a.await } else { 0 };`. Each branch is lowered with
   `k = Join { label: J, bind: v, .. }`. The statements after it become segment `J`.
   That is how branches **merge**: the code after an `if` is generated once, not copied
   into each branch. Branches therefore form a DAG, not a tree.
4. A loop containing `.await` becomes three kinds of segment: head, body and exit (§6).
5. A tail expression goes to `k`. With `Tail` it becomes a Return terminator; with
   `Join` it becomes the jump.

A branch whose tail is the flow's own tail (`Cont::Tail`) needs no join: each branch
returns directly.

### 3.3 An example

```rust
pub async fn f(&mut self, t: AccountId, n: u64) -> u64 {
    let a = n + 1;
    let r = val(ext(t.clone()).get().await);    // await #0
    let b = if r > a {
        val(ext(t).get().await)                 // await #1
    } else {
        0
    };
    a + b
}
```

lowers to four segments:

```
seg 0: let a = n + 1;
       AWAIT ext(t.clone()).get() → seg 1, carrying {t, a}      (n is dead)
seg 1: restore t, a; let r = val(<result>);
       if r > a { AWAIT ext(t).get() → seg 2, carrying {a} }
       else     { let b = 0; JOIN → seg 3, carrying {a, b} }
seg 2: restore a; let b = val(<result>); JOIN → seg 3, carrying {a, b}
seg 3: restore a, b; RETURN a + b
```

Segment 3 runs in the receipt of segment 2 when the `then` branch is taken, and in the
receipt of segment 1 when the `else` branch is taken. A receipt runs a *path* of segments,
from the segment its continuation names up to the first Await or Return on that path.

### 3.4 Rewriting user code

Inside a segment, user code changes as little as possible (`analysis::Rewriter`):

- `return e` becomes `return returning(e, exit)`, and `e?` becomes an early return of the
  residual. Each exit gets an index into a table of `(kind, file:line)` entries, which the
  trace uses to say where a flow ended. Closures, `async` blocks and nested items keep
  their own `return` and `?`.
- `return call.forward()` becomes `return forwarding(call, exit)`. A `.forward()` anywhere
  else is a compile error, because it has to end the flow.
- `self` becomes `__flow_self`, a lazily loaded reference to the contract state (§7.4).
  This is done at the token level, so it reaches into macros too. Nested items were already
  taken out (§2), so their own `self` is unaffected.
- `break` and `continue` in a lowered loop become jumps (§6).

## 4. Environments: liveness, stashing and types

### 4.1 What a continuation carries

The environment of a continuation is the set of locals that are **in scope** at the jump
and **live** after it: their current values may be read later. Carrying fewer would
change the program. Carrying more is semantically harmless: the extra value is restored
and never read. But it costs bytes, and it can make valid code fail to compile, for
example when the extra local was moved earlier, or has no size bound.

### 4.2 Liveness

Liveness is computed syntactically, as a backward dataflow analysis over each statement
list (`analysis::live_before`):

```
live_before([], L)        = L
live_before(s :: rest, L) = uses(s) ∪ (live_before(rest, L) − bound(s))
```

- `uses(s)` is every single-segment path in `s`, every identifier inside a macro's tokens,
  and every inline format argument (`"{amount}"`).
- `bound(s)` is the set of names that a `let` pattern at this level binds.

`L` (`live_out`) is what is live after the enclosing construct. Each await boundary,
split and loop exit passes it down. For a split `let p = if .. { } else { };`, the
branches are analysed with `L − bound(p)`, because the join binds those names. A loop's head is
reached from before the loop and from the end of each iteration, and it leads to the body
or, through `break` or the bound, to the code after the loop (`R`). So what is live there
is the least solution of `H = live_before(check ; body, H ∪ R) ∪ R`. Here `check` is the
head's condition, or its `for` pattern, which binds names like a `let`. The body only
passes on what it doesn't bind itself, so the solution has the closed form
`H = live_before(check ; body, R) ∪ R`, which is what the lowering computes. No
iteration is needed.

The analysis is an **over-approximation** of true liveness, and that is the property it
needs (§4.1). It over-approximates in three places:

- a use in a nested scope that shadows the name still counts;
- a `let` only kills a name at the level of the list being analysed;
- identifiers in macros count, even when they aren't variables.

It never under-approximates. Every way to read a local mentions its name, either as a
path or as a token in a macro.

`Scope` maps names to variable ids and models Rust's shadowing: a `let x` creates a new
id. `carry(scope, live)` looks each live name up in the scope. Shadowing is a hazard
only where two bindings of one name could both be needed after a merge. The lowering
refuses those cases with a message ("`x` is shadowed inside a branch that awaits…").

### 4.3 Types through `Witness`

A continuation stores each local as an untyped Borsh blob, `Vec<u8>`. Decoding it needs
the local's type, and the user didn't write one. near-flow lets rustc infer it with one
**phantom witness** per carried local, declared once at the top of the step function:

```rust
let __flow_w3 = Witness::new();          // Witness<T>, T unknown
...
// segment where `a` is bound:
let a = n + 1;
__flow_w3.bind(&a);                      // T := typeof(a)
...
// segment where `a` is restored:
let a = __flow_w3.restore(vars.next());  // returns T; decodes with T's BorshDeserialize
```

`Witness<T>` is `PhantomData<fn() -> T>`, so it is zero-sized. Inference runs over the
whole function body, so `T` gets unified across segments that run in different receipts.
That is why all segments live in one function.

The lowering runs **twice** (`lower` → `run_pass`):

1. The first pass discovers which locals are ever carried.
2. The second pass emits `bind` calls for exactly those variables.

Binding every local would extend borrows through the witness and reject code that is
valid.

### 4.4 Stash and restore are a move

`stash(x)` encodes `x` and then calls `mem::forget(x)`. `restore` decodes a fresh value.
Together they implement a **move** of `x` into the next segment, so a value's `Drop` runs
exactly once, in the segment where its last restored copy goes out of scope. This
requires Borsh encoding to be a faithful round trip for every carried type
(`decode(encode(x)) ≅ x`). That holds for derived impls, except for fields marked
`#[borsh(skip)]`, which come back as their default. Joins (same receipt) stash too, so
that every jump has one shape. A value live across a join is always live across an
`.await` on some path into the join (otherwise there would be nothing to merge), so this
requires nothing new of its type.

### 4.5 Size bounds and layouts

Gas for a receipt depends on its argument size, so the budget needs an upper bound on
every continuation (§8). A local carried across an `.await` must therefore implement
`MaxBorshSize` (from the `borsh-bounded` crate), whose `MAX_BORSH_SIZE` is an upper bound
on its encoding. The exception is a local marked `#[flow(unbounded)]`, which is charged
against `max_continuation_len` and checked at run time.

The bound is derived from the type and follows the encoding structurally:

- `Option<T>` is `1 + |T|`;
- a struct is the sum of its fields;
- an enum is `1 +` the maximum over its variants;
- `BoundedVec<T, N>` is `4 + N·|T|`.

At each `.await`, the carried locals are bound to a `CarriedWitness` as a type-level list
`(&A, (&B, ()))`. From this list, the bound of the whole continuation is computed
*as a type*: `bound::Continuation<Carried<..>, W, LABELS, NOTES>` is the `Continuation`
struct with every field's type replaced by a bounded one. So the bound and the real
encoding can't drift apart; a golden test checks that they encode identically
(`tests/format.rs`). At run time, `await_exit` compares the actual encoded length with the
bound it planned and refuses anything longer.

`MaxBorshSize` also provides `BORSH_LAYOUT`, a 64-bit hash of the type's *encoding shape*
(constructors, field order, element layouts). The carried list's layout gets mixed into
the continuation's schema (§4.6).

### 4.6 Schemas: which code may resume a continuation

A continuation is only meaningful to the code that wrote it: step numbers and blob order
are artefacts of one particular lowering. Each continuation therefore carries

```
schema = layout_hash("schema", [ code(step), layout(carried locals at this .await) ])
code(step) = fnv64(schema_base / flow name / step / canonical tokens of the flow's signature and body)
```

`schema_base` covers `FORMAT_VERSION`, the `#[flow(..)]` arguments and
`schema_version`. The first thing a resumed segment does is `check_layout`, which
recomputes the expected schema from the running code and panics on a mismatch. The
finalizer then reports the flow as failed.

This makes resumption **sound across upgrades**: a continuation resumes only when the
flow's code is token-for-token identical *and* every carried value has the same encoding
shape. Tokens are canonicalized, so formatting changes and moving the flow within its file
don't count.

## 5. Evaluation order: hoisting an `.await`

In `let v = f(a, call.await);`, the call is evaluated in this receipt and `f` in the next.
The lowering **hoists** the awaited expression out of the statement
(`analysis::hoist_stmt`):

```
seg n:   let __flow_call = call; AWAIT → seg n+1
seg n+1: let __flow_awaited_k = <result>; let v = f(a, __flow_awaited_k);
```

Rust evaluates operands left to right, so this is only correct if moving `call` ahead of
the operands written before it changes nothing. The hoister walks the statement in
evaluation order, through call arguments, method receivers, binary operands, struct
fields, `?`, casts, references, the condition of an `if` and the scrutinee of a `match`.
Only *unconditionally evaluated* positions are considered; branches are splits (§3.2). The
hoist is allowed only if every operand evaluated before the `.await`:

1. is **pure**: a path other than `self`, a literal, or a reference to one of those. Its
   evaluation then has no side effects and doesn't depend on contract state; and
2. is **not named by the awaited expression**. The awaited expression now runs first, and
   it could change a local it names (`f(n, call(bump(&mut n)).await)`). A local it doesn't
   name can only be changed through `unsafe` aliasing, so its value is the same on both
   sides of the move.

Under those two conditions the original order (operands, then the call) and the hoisted
order (the call, then the operands) compute the same values. Anything else
(`foo(a(), call.await)`, `self.x + call.await`) is a compile error that asks the user to
bind it with `let` first. Assignment `x = call.await` evaluates its right side first in
Rust, so it needs no condition. A compound assignment's place must be pure, like any
other operand.

## 6. Loops

A loop containing an `.await` needs `#[max_iterations(N)]`, because the gas budget must
cover every iteration (§8). The lowering turns the loop into three kinds of segment:

```
pre:   [for] let mut items = bounded_items::<_, N>(iterable);   // first N, reversed
       let mut iter: u64 = 0;
       JOIN → head
head:  restore inputs
       [while/loop] if iter >= N { trace "reached bound"; JOIN → exit }
       [while]      if !cond { JOIN → exit }       (or `let p = e else { JOIN → exit }`)
       [for]        let Some(pat) = items.pop() else { JOIN → exit }
       iter += 1;
       body …  (its tail: JOIN → head;  `continue` → head;  `break` → exit)
exit:  restore inputs; the code after the loop
```

- **Termination.** `iter` counts the iterations started, and it is carried like any other
  local. The check `iter >= N` comes *before* the condition, so a loop that has reached
  its bound never evaluates its condition again. A `for` loop takes at most `N` items up
  front (`BoundedVec<_, N>`). They are reversed, so `pop()` yields them in their original
  order, and the buffer is carried across the `.await`s. Both forms run at most `N`
  iterations, and the remaining-iteration count `N − iter` that the gas plan uses (§8.2)
  never goes negative.
- **Semantics.** A loop stops silently when it reaches its bound, like `.take(N)`. That
  is why a lowered loop can't have a value (`break v`): it might never execute that
  `break`.
- **Scopes.** Everything live at the head is carried across each iteration and into the
  exit. A name the body shadows can't also be one of those, so the lowering refuses it.
- `break` and `continue`, labelled or not, are rewritten into jumps by the `Rewriter`,
  which keeps a stack of enclosing lowered loops.

An iteration that doesn't reach its `.await` (for example, one that takes the `else` of
an `if`) jumps back to the head within the same receipt. `N` bounds those iterations too.

## 7. The runtime protocol

### 7.1 Receipts

```
entry (step 0) ── call(s) ──► resume k ──► finalize k
                                 │             ▲
                                 └─ awaits again: call(s) ──► resume k+1 ──► finalize k+1
```

`schedule_step` builds `join(calls).then(resume).then(finalize)`. The resume receipt's
arguments are the Borsh-encoded `Continuation`. The resume calls `__flow_f_step` with the
call results; the step function (§3.1) runs and returns an `Exit`. What happens next
depends on it (`finish_resume`):

- **Await.** Schedule the next `calls → resume → finalize` chain and *return* its finalizer
  (`promise_return`). The finalizer below then receives the outcome of the finalizer
  above, so outcomes travel down the stack of finalizers as the flow unwinds.
- **Return / Fail.** Return a `FlowOutcome` (`Done{value, exit}` or `Failed{error, exit}`)
  as an ordinary successful value.
- **Forward.** Schedule the forwarded call, followed by `__flow_wrap`, which turns its
  result into a `FlowOutcome`, and return that.

**Finalizers** turn failure into data. A finalizer reads its resume's result. If the
resume panicked, its state changes are reverted (receipts are atomic), so there is nothing
to undo. The finalizer then ends the flow (releasing its locks) and produces
`Failed{exit: PANICKED}`. A finalizer that isn't outermost returns the outcome to the one
below it. The outermost one, attached by the entry method, returns the value to the
original caller, or creates a `__flow_reject` receipt that panics with the error. The
caller thus sees an ordinary failure, *after* the flow's committed steps have stayed
committed.

Step 0 is different. It runs inside the caller's transaction, so an `Err` there simply
panics. Nothing external has happened yet, so reverting everything is exactly right.

### 7.2 Failure semantics

| Event | Effect |
|---|---|
| A step returns `Err(e)` in step 0 | The entry panics: the whole transaction reverts |
| A step returns `Err(e)` later | The step commits (including compensation written in it), and the caller sees a failure |
| A step panics | Only that step reverts. The finalizer releases the flow's locks and reports the failure |
| An awaited call fails | The step resumes with `Err(..)` in its `CallResult`. Handling it is ordinary code |
| A continuation from other code or types | `check_layout` panics, so the step fails (§4.6) |
| A continuation of an abandoned flow | `check_alive` panics, so the step fails |

### 7.3 One flow per receipt

At most one flow's step may run in a receipt (ADR 0008). `begin_step` sets a
receipt-global flag and panics if it was already set. This keeps a receipt's gas plan and
its calls under one flow, and makes the "current flow" (used by locks and detached calls)
well defined. On wasm, globals die with the receipt. In native tests, the tester resets
them for each simulated receipt, and `StepGuard` resets them when a step unwinds.

### 7.4 Contract state

The entry method borrows `&mut self` from near-sdk. A resume receipt uses
`State::Lazy`, which reads the state from storage on the first use of `self` and writes
it back after the step. Between steps, other transactions may change the state. That is
the reason locks exist.

### 7.5 Flow identity, locks and draining

**Flow ids** are allocated from a counter in storage when a flow first needs one: when it
takes a lock, or when it awaits for the first time. A flow that ends in step 0 without
locking has no id.

**Locks** (`Locks<K>`) record `holder = flow id` under a key. A second flow gets
`Err(Locked)` (with an optional expiry, after which a lock can be taken over). Each flow
also has a list of the keys it holds, so ending a flow releases every lock it holds without
the flow having to carry anything. A flow ends in one of four ways:

- `end_step`, when the flow returns, fails or forwards;
- the finalizer, when a step panics;
- `drain::abandon`;
- (in step 0) the transaction reverting.

So a lock is released on every way a flow can end.

**Draining.** A flow is recorded *in flight* from its first `.await` until it ends. The
records form a doubly linked list in storage. The head is stored under `__nf:in_flight`,
and each record holds its neighbours' ids, so adding or removing a flow touches a fixed
number of entries, however many flows are in flight. `drain::start` stops new flows.
`assert_drained`, called by the migration that ships with new code, refuses the upgrade
while the head key exists. Because of that, upgrades never strand a continuation by
accident. If one is stranded deliberately, `check_layout` refuses it.

## 8. Gas

### 8.1 The obligation

Every receipt near-flow creates gets *static* gas, fixed when the receipt is created. A
resume receipt's static gas has to cover its own step, plus everything it creates, for
the rest of the flow. The entry checks up front that the caller attached enough gas for
the most expensive path through the whole flow: before step 0 runs, with every size at its
bound but its parameters, at their length, and the arguments of the calls its receipt
schedules, left out; then at each of those `.await`s (outside loops), with its calls'
arguments as built. A failed check panics in the entry's receipt, so nothing commits
either way. The design rule (ADR 0002) is: **no
underestimate is hidden**. Every cost is either bounded by construction, measured on every
path by profiling, or a compile error.

### 8.2 The step graph and the plan

The lowering produces a graph with one node per segment. It has two kinds of edge: an
Await edge, which crosses to a new receipt, and a Join edge, which stays in the same
receipt (`Lowered::edges`). A **receipt** is a segment that an Await edge points to,
together with everything reachable from it by Join edges.

Back edges (from a loop body to its head) are cut. The plan then computes, as an
expression tree `G` (`Lit`, `Sum`, `Max`, `Times(N, ·)`, and size terms), the cost of the
most expensive path from each receipt to the end. It works like a longest-path
computation on a DAG: `Max` over branches, `Sum` along a path. A receipt inside loops
reserves

```
A + Σ_L  I_L × (N_L − iter_L)
```

- `A` is the cost of the rest of the flow, if every enclosing loop stopped after its
  current iteration.
- `I_L` is the cost of one more iteration of loop `L`, with its inner loops at their full
  bound (`Times`).

Both are computed by the same graph walk, in two modes: in `Mode::Flow`, reaching a
loop's head leaves the loop; in `Mode::Iteration(L)`, reaching `L`'s head or exit ends
the iteration. `iter_L` counts the iterations *started* (§6), so `N_L − iter_L` is the
number of iterations still to come.

### 8.3 Where the numbers come from

- **Code costs** (the wasm a receipt executes) come from `flow-gas.lock`, written by
  `cargo near-flow profile`. It runs the sandbox tests with a profiling build and records,
  for each receipt and call site, the worst gas used plus a margin (20%, but at least
  0.25 Tgas). Each entry is keyed by the step's layout hash: a changed step is *stale*, and
  a missing one is a *gap*. Either fails the wasm build. A flow marked
  `#[flow(unprofiled)]` opts out, and plans from defaults.
- **Size costs** come from the bounds in §4.5. The step function computes a table of sizes
  at run time: the state length, and the bounds of parameters, results and
  continuations. Each reservation is evaluated from that table. Every size has a runtime
  check that refuses a value over its bound, so the plan can't be exceeded silently.
- **Protocol fees** (receipt creation, per-byte costs, dependencies) come from
  `near_flow_profile::costs`, one source shared by the planner, the runtime and the
  profiler.

## 9. Invariants

The code maintains the following invariants. Each is listed with what enforces it.

| # | Invariant | Enforced by |
|---|---|---|
| 1 | **Semantic preservation.** On every path, a lowered flow computes what the `async fn` would compute if each `.await` returned its call's result immediately, except that the contract state may change between steps | §3–§6: segments preserve statement order; hoisting preserves evaluation order (§5); environments contain every live local (§4.2); stash/restore is a move (§4.4) |
| 2 | **Unsupported positions are rejected, not lowered wrongly.** | `check_forbidden`, the hoister's `blocked` errors, the shadowing checks |
| 3 | **A continuation resumes only the code and types that created it.** | Schema = hash(code of the step, layout of the carried values), checked by `check_layout` (§4.6) |
| 4 | **Every loop containing `.await` terminates within `N` iterations.** | `iter` is checked before the condition. `for` buffers at most `N` items (§6) |
| 5 | **A receipt runs at most one flow.** | `FLOW_RAN` in `begin_step` (§7.3) |
| 6 | **Every flow ends exactly once, and ending it releases its locks and its in-flight record.** | `end_step` on Return/Fail/Forward, the finalizer on panic, `abandon`. `check_alive` refuses a flow that has already ended |
| 7 | **The caller sees exactly one outcome, after every step has committed or reverted.** | The finalizer chain: only the outermost finalizer reports (§7.1) |
| 8 | **No size exceeds its bound unnoticed.** | `await_exit` (continuations), `check_args` (arguments), result caps (`promise_result_checked`), `finish_resume` (outcomes) |
| 9 | **near-flow's own work per receipt has a fixed cost.** Gas never depends on how many *other* flows exist. | The in-flight list is linked: O(1) to add or remove a flow (§7.5) |
| 10 | **A flow is in flight exactly while `__nf:in_flight` exists.** Every near-flow version keeps this key. | `drain::record_step` and `drain::end_flow` |

## 10. Known limits

These are deliberate restrictions, or residual approximations, of the implementation:

- **Liveness is syntactic** (§4.2), so it can still reject valid code in one case. A local
  moved before an `.await` and bound again only in a nested scope after it (`{ let x = ..; use(x) }`)
  still counts as live, and stashing the moved value is a compile error. Renaming the inner
  binding fixes it.
- **Pattern names starting with an uppercase letter are treated as constants**, as rustc's
  naming conventions assume. A local named `N` that lives across an `.await` isn't carried.
  The next segment then fails to compile; it never silently reads something else, unless
  an uppercase `fn` item of the same name is in scope, which is vanishingly rare.
- **Interleaving.** Between two steps, other transactions run. Locks provide mutual
  exclusion; nothing else does.
- **Data-dependent user code** (a plain loop over stored data, for example) is only as
  bounded as its profile. ADR 0002 lists these cases.
- **The lock list per flow** grows with the number of locks that flow holds. This is the
  flow's own data, which is why it is profiled like user code.
- **`#[private]` resume methods** accept any continuation signed by the contract's own
  account. That account can already deploy arbitrary code, so this grants nothing new.

## 11. Where things are tested

| Area | Tests |
|---|---|
| Lowering shapes (branches, joins, loops, hoisting, liveness) | `near-flow/tests/lowering.rs`, `loops.rs`, run by `FlowTester` |
| Rejections and generated structure | unit tests in `near-flow-macros/src/flows.rs` |
| Gas planning | unit tests in `near-flow-macros/src/gas.rs`; `near-flow/tests/unprofiled_gas.rs` |
| Encodings and bounds | `near-flow/tests/format.rs` (golden fixtures, guarded by `FORMAT_VERSION`) |
| Size caps | `near-flow/tests/caps.rs` |
| Real receipts and gas | `examples/sandbox-tests` (near-workspaces), which also drives `cargo near-flow profile` |
