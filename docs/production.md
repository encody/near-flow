# Production

What to watch for once a near-flow contract is deployed. Budgets and profiling are in
[gas.md](gas.md), upgrades in [upgrades.md](upgrades.md).

## Protocol fee changes

The protocol's fees and host costs are compiled into every contract, as of protocol
version 88 (`near_flow_gas::costs::fees`). A budget is only as good as those numbers: if a
protocol upgrade raises a fee, deployed budgets can come up short. When that happens,
update near-flow to a release with the new fees, profile again and redeploy, draining first
([ADR 0002](adr/0002-gas-never-underestimates.md), "Outside the guarantee").
`cargo near-flow profile` fails when the sandbox charges other fees than near-flow's, but
the sandbox can lag the network: compare the network's fees yourself when a protocol upgrade
is announced. The RPC's `EXPERIMENTAL_protocol_config` method returns them, as
`runtime_config`.

## Upgrades

Drain the contract's flows before deploying new code, so no flow in flight resumes into
code that didn't create it. The steps and the alternative (bumping the schema version) are
in [upgrades.md](upgrades.md).

## Gas reports

A resume receipt or finalizer whose own code used more than 90% of what its reservation
left it logs a line like:

```text
near-flow: <flow> <id>: step 2 used 93% of the 1.2 Tgas reserved for its own code
```

([gas.md](gas.md#warnings-and-reports); the threshold is
`#[flow(report_gas_above_percent = ..)]`). The step still succeeded, but its state, inputs
or callees have grown past what profiling saw, and it may run out of gas next. Profile
again with test data at least as large as production's (more state, longer inputs, a
callee closer to the real one), or, where tests can't reach the worst case, set gas at the
cost site (`.reserve_gas`, `reserve_gas!`; see [gas settings](gas.md#gas-settings)). Then
redeploy, draining first.

## Security

- **No locks.** Other transactions run between a flow's steps, and plain methods and other
  flows can change state meanwhile. Before an `.await`, a flow moves what it works on out of
  shared state (debit the balance, remove the offer from the book) and carries it across;
  nothing else can reach state that isn't there ([guide](guide.md#the-api), concurrency;
  [ADR 0009](adr/0009-no-locks.md)).
- **Compensation** goes in a `let ... else` or `match` on the awaited result, and commits
  with its step. A panic reverts only its own step: a panic in a resume step after the
  move-out leaves the moved state out, and recovering it takes an administrative method.
- **What "gas never underestimates" promises.** Each receipt's reservation covers its fees
  at the protocol's costs, its sizes at their bounds, and its code as profiled plus a margin
  ([ADR 0002](adr/0002-gas-never-underestimates.md)). The synchronous code in a step is
  measured, not bounded, and only on the paths and data the tests reached. A step that meets
  larger data in production than in tests (a longer stored value, more stored entries to
  iterate) can run out of gas. In the entry, the receipt reverts as a whole and nothing
  commits; in a resume step, the step reverts after the calls before it committed, so its
  compensation never runs, and the flow fails. The gas reports above are the warning.
- **Recursion.** A flow that awaits a call to its own contract can recurse to a depth its
  arguments or state decide. Nothing declares that depth: gas bounds it, at whatever depth
  the tests reached ([#74](https://github.com/encody/near-flow/issues/74)).
- **Stuck flows.** A flow with no progress for `stale_after_blocks` (500 by default) is
  stuck, which almost always means a bug in near-flow or the contract. Expose
  `near_flow::drain::stuck(..)` and `near_flow::drain::abandon(..)` in admin methods, and
  investigate before abandoning one: abandoning stops the flow for good, and whatever it
  moved out of shared state stays out ([upgrades.md](upgrades.md);
  [ADR 0001](adr/0001-near-flow.md), Stuck flows).
