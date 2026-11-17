"""Topology B, written out as the near-flow macro would generate it.

- entry: runs step 0, checks the gas budget up front, then schedules
  call_1 -> resume_1 -> finalize_1 (outermost) and promise_returns finalize_1.
- resume_k: restores locals, reads call_k's result, runs the step. If it awaits again, it
  schedules call_{k+1} -> resume_{k+1} -> finalize_{k+1} itself and promise_returns that
  finalizer. Otherwise it returns an envelope: Done / Failed, or forwards a tail call
  through a wrap receipt. Normal exits release the flow's locks in the same receipt.
- finalize_k: sees resume_k's outcome (or, through promise_return, the next finalizer's
  envelope). A failed result can only mean resume_k panicked: release locks, wrap as
  Failed. Inner finalizers return the envelope; the outermost converts it into the
  caller's result, scheduling __flow_reject on failure.
"""
from model import TGAS, FN_CALL_BASE, PROMISE_CREATE, Panic

FINALIZE_GAS = 6 * TGAS            # reserved, weight 0: base + small work + room to schedule reject
REJECT_GAS = FN_CALL_BASE
WRAP_GAS = FN_CALL_BASE + 1 * TGAS


class Call:
    def __init__(self, receiver, method, args=None, static=5 * TGAS, weight=1):
        self.receiver, self.method, self.args, self.static, self.weight = receiver, method, args or {}, static, weight


class Flow:
    """steps[k](ctx, locals, results) -> outcome. results = this step's call results.
    Outcomes: ("await", [Call..], locals) | ("done", v) | ("fail", e) | ("forward", Call).
    path: [(call_static, resume_bound), ...] for the most expensive path (the lockfile)."""
    def __init__(self, name, steps, path, entry_bound=1 * TGAS, forwards=False):
        self.name, self.steps, self.path, self.entry_bound, self.forwards = name, steps, path, entry_bound, forwards

    def resume_budget(self, k):
        """Gas resume_k needs for itself plus everything it may schedule."""
        call_static, bound = self.path[k - 1]
        g = FN_CALL_BASE + bound
        if k < len(self.path):
            next_static, _ = self.path[k]
            g += 3 * PROMISE_CREATE + next_static + self.resume_budget(k + 1) + FINALIZE_GAS
        elif self.forwards:
            g += 2 * PROMISE_CREATE + 5 * TGAS + WRAP_GAS
        return g

    def entry_budget(self):
        first_static, _ = self.path[0]
        return FN_CALL_BASE + self.entry_bound + 3 * PROMISE_CREATE + first_static + self.resume_budget(1) + FINALIZE_GAS


def release_locks(ctx, flow_id):
    locks = ctx.state.setdefault("locks", {})
    for k in [k for k, v in locks.items() if v == flow_id]:
        del locks[k]


def acquire_lock(ctx, flow_id, key):
    locks = ctx.state.setdefault("locks", {})
    if key in locks:
        raise Panic(f"lock {key!r} held by flow {locks[key]}")
    locks[key] = flow_id


def _schedule(ctx, flow, k, calls, local, flow_id, outer):
    ps = [ctx.call(c.receiver, c.method, c.args, c.static, c.weight) for c in calls]
    joined = ps[0] if len(ps) == 1 else ctx.join(*ps)
    resume = ctx.call(ctx.me, f"__flow_{flow.name}_resume",
                      {"step": k, "local": local, "flow_id": flow_id, "n": len(calls)},
                      static=flow.resume_budget(k), weight=1, after=joined)
    fin = ctx.call(ctx.me, f"__flow_{flow.name}_finalize", {"flow_id": flow_id, "outer": outer},
                   static=FINALIZE_GAS, weight=0, after=resume)
    ctx.ret(fin)


def _exit(ctx, flow, outcome, flow_id):
    kind = outcome[0]
    release_locks(ctx, flow_id)
    if kind == "done":
        return ("Done", outcome[1])
    if kind == "fail":
        return ("Failed", outcome[1])
    if kind == "forward":
        c = outcome[1]
        p = ctx.call(c.receiver, c.method, c.args, c.static, c.weight)
        w = ctx.call(ctx.me, "__flow_wrap", {}, static=WRAP_GAS, weight=0, after=p)
        ctx.ret(w)
        return None
    raise AssertionError(kind)


def install(contract, flow):
    def entry(ctx, args):
        flow_id = ctx.r.id
        need = flow.entry_budget()
        if ctx.r.gas < need:
            raise Panic(f"insufficient prepaid gas: need {need / TGAS:.1f} Tgas")
        outcome = flow.steps[0](ctx, dict(args, flow_id=flow_id), None)
        if outcome[0] == "fail":
            raise Panic(f"step 0 returned Err({outcome[1]})")   # step 0: Err reverts
        if outcome[0] == "await":
            _schedule(ctx, flow, 1, outcome[1], outcome[2], flow_id, outer=True)
            return None
        return outcome[1]                                       # completed without awaiting

    def resume(ctx, args):
        k, flow_id = args["step"], args["flow_id"]
        results = ctx.results()
        outcome = flow.steps[k](ctx, args["local"], results)
        if outcome[0] == "await":
            _schedule(ctx, flow, k + 1, outcome[1], outcome[2], flow_id, outer=False)
            return None
        return _exit(ctx, flow, outcome, flow_id)

    def finalize(ctx, args):
        (res,) = ctx.results()
        if res[0] == "failed":            # resume_k itself panicked (or a finalizer below failed)
            release_locks(ctx, args["flow_id"])
            env = ("Failed", f"panic: {res[1]}")
        else:
            env = res[1]
            assert isinstance(env, tuple) and env[0] in ("Done", "Failed", "FwdOk", "FwdReverted"), env
        if not args["outer"]:
            return env
        if env[0] == "Done":
            return env[1]
        if env[0] == "FwdOk":
            return env[1]
        ctx.ret(ctx.call(ctx.me, "__flow_reject", {"why": env[1] if len(env) > 1 else "forwarded call reverted"},
                         static=REJECT_GAS, weight=0))
        return None

    contract[flow.name] = entry
    contract[f"__flow_{flow.name}_resume"] = resume
    contract[f"__flow_{flow.name}_finalize"] = finalize
    contract.setdefault("__flow_wrap", lambda ctx, a: ("FwdOk", ctx.results()[0][1]) if ctx.results()[0][0] == "ok" else ("FwdReverted",))
    contract.setdefault("__flow_reject", lambda ctx, a: (_ for _ in ()).throw(Panic(f"flow failed: {a['why']}")))
