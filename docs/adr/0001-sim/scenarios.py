"""Edge-case flows for topology B. Each scenario states what must hold, then checks it."""
import sys
from model import Runtime, TGAS, MAX_PREPAID, Panic
from nearflow import Flow, Call, install, acquire_lock, FINALIZE_GAS


# --- callee contracts ------------------------------------------------------------
def ft_transfer(ctx, a):
    if a.get("fail"):
        raise Panic("ft_transfer: insufficient balance")
    ctx.state.setdefault("sent", []).append(a.get("amount"))
    return None

def ft_heavy(ctx, a):
    ctx.burn(20 * TGAS)
    return "heavy done"

def ft_chain(ctx, a):  # like ft_transfer_call: the callee makes its own call and returns that promise
    p = ctx.call("ft", "get", {"v": a["v"]}, static=5 * TGAS)
    q = ctx.call("ft", "get_plus_one", {}, static=5 * TGAS, after=p)
    ctx.ret(q)

FT = {
    "get": lambda ctx, a: a["v"],
    "get_plus_one": lambda ctx, a: ctx.results()[0][1] + 1,
    "ft_transfer": ft_transfer,
    "heavy": ft_heavy,
    "chain": ft_chain,
}


# --- helpers used by flow steps -------------------------------------------------------
def bal(ctx):
    return ctx.state.setdefault("bal", {})

def debit(ctx, user, amount):
    b = bal(ctx)
    if b.get(user, 0) < amount:
        return False
    b[user] -= amount
    return True

def credit(ctx, user, amount):
    bal(ctx)[user] = bal(ctx).get(user, 0) + amount

def reverted(res):
    return res[0] == "failed"


# --- flows on the exchange contract --------------------------------------------------
STEP = (5 * TGAS, 1 * TGAS)   # (call static gas, resume bound) for an ordinary step

def withdraw_steps(fail_transfer=False, panic_after=False, panic_in_else=False, lock=False):
    def s0(ctx, a, _):
        if lock:
            acquire_lock(ctx, a["flow_id"], "pool")
        if not debit(ctx, a["user"], a["amount"]):
            return ("fail", "Insufficient")
        return ("await", [Call("ft", "ft_transfer", {"amount": a["amount"], "fail": fail_transfer})],
                {"user": a["user"], "amount": a["amount"]})
    def s1(ctx, l, res):
        if reverted(res[0]):                      # let Ok(_) = ... else { refund; return Err }
            credit(ctx, l["user"], l["amount"])
            if panic_in_else:
                raise Panic("bug inside the else branch")
            return ("fail", "TransferFailed")
        if panic_after:
            raise Panic("bug after a successful transfer")
        return ("done", l["amount"])
    return [s0, s1]

def three_steps():
    def s0(ctx, a, _):
        return ("await", [Call("ft", "get", {"v": 1})], {"acc": 0})
    def mk(nxt):
        def s(ctx, l, res):
            acc = l["acc"] + res[0][1]
            return ("await", [Call("ft", "get", {"v": nxt})], {"acc": acc}) if nxt else ("done", acc)
        return s
    return [s0, mk(2), mk(3), mk(None)]

def loop_steps(n):
    def s0(ctx, a, _):
        return ("await", [Call("ft", "get", {"v": 1})], {"acc": 0, "i": 1})
    def s(ctx, l, res):
        acc, i = l["acc"] + res[0][1], l["i"]
        return ("await", [Call("ft", "get", {"v": 1})], {"acc": acc, "i": i + 1}) if i < n else ("done", acc)
    return [s0] + [s] * n

def forward_steps(fail):
    def s0(ctx, a, _):
        return ("await", [Call("ft", "get", {"v": 5})], {})
    def s1(ctx, l, res):
        if fail:
            return ("forward", Call("ft", "ft_transfer", {"fail": True}))
        return ("forward", Call("ft", "get", {"v": res[0][1] * 2}))
    return [s0, s1]

def join_steps():
    def s0(ctx, a, _):
        return ("await", [Call("ft", "get", {"v": 7}), Call("ft", "ft_transfer", {"fail": True})], {})
    def s1(ctx, l, res):
        return ("done", ["Reverted" if reverted(r) else r[1] for r in res])
    return [s0, s1]

def callee_oog_steps():
    def s0(ctx, a, _):
        debit(ctx, "alice", 10)
        return ("await", [Call("ft", "heavy", static=3 * TGAS, weight=0)], {})
    def s1(ctx, l, res):
        if reverted(res[0]):
            credit(ctx, "alice", 10)
            return ("fail", "callee ran out of gas")
        return ("done", res[0][1])
    return [s0, s1]

def resume_oog_steps():
    def s0(ctx, a, _):
        acquire_lock(ctx, a["flow_id"], "pool")
        return ("await", [Call("ft", "get", {"v": 1}, weight=0)], {})
    def s1(ctx, l, res):
        ctx.burn(20 * TGAS)                       # far over the lockfile bound of 1 Tgas
        return ("done", res[0][1])
    return [s0, s1]

def chain_steps():
    def s0(ctx, a, _):
        return ("await", [Call("ft", "chain", {"v": 41}, static=20 * TGAS)], {})
    def s1(ctx, l, res):
        return ("done", res[0][1])
    return [s0, s1]

def detach_steps():
    def s0(ctx, a, _):
        ctx.call("ft", "ft_transfer", {"amount": 1}, static=5 * TGAS)   # .detach(): no resume, no result
        return ("await", [Call("ft", "get", {"v": 3})], {})
    def s1(ctx, l, res):
        return ("done", res[0][1])
    return [s0, s1]

def nested_steps(inner_fails):
    def s0(ctx, a, _):
        inner = VAULT_FLOWS["fails" if inner_fails else "ok"]
        return ("await", [Call("vault", inner.name, {}, static=inner.entry_budget(), weight=0)], {})
    def s1(ctx, l, res):
        return ("done", "inner Reverted" if reverted(res[0]) else res[0][1])
    return [s0, s1]


def vault_steps(fail):
    def s0(ctx, a, _):
        return ("await", [Call("ft", "ft_transfer", {"fail": fail})], {})
    def s1(ctx, l, res):
        return ("fail", "inner transfer reverted") if reverted(res[0]) else ("done", "inner ok")
    return [s0, s1]

VAULT_FLOWS = {
    "ok": Flow("vault_ok", vault_steps(False), [STEP]),
    "fails": Flow("vault_fails", vault_steps(True), [STEP]),
}

FLOWS = {
    "withdraw": Flow("withdraw", withdraw_steps(), [STEP]),
    "withdraw_revert": Flow("withdraw_revert", withdraw_steps(fail_transfer=True), [STEP]),
    "withdraw_panic_after": Flow("withdraw_panic_after", withdraw_steps(panic_after=True, lock=True), [STEP]),
    "withdraw_panic_in_else": Flow("withdraw_panic_in_else", withdraw_steps(fail_transfer=True, panic_in_else=True), [STEP]),
    "withdraw_locked": Flow("withdraw_locked", withdraw_steps(lock=True), [STEP]),
    "three": Flow("three", three_steps(), [STEP] * 3),
    "forward_ok": Flow("forward_ok", forward_steps(False), [STEP], forwards=True),
    "forward_revert": Flow("forward_revert", forward_steps(True), [STEP], forwards=True),
    "join": Flow("join", join_steps(), [(10 * TGAS, 1 * TGAS)]),
    "callee_oog": Flow("callee_oog", callee_oog_steps(), [(3 * TGAS, 1 * TGAS)]),
    "resume_oog": Flow("resume_oog", resume_oog_steps(), [STEP]),
    "chain": Flow("chain", chain_steps(), [(20 * TGAS, 1 * TGAS)]),
    "detach": Flow("detach", detach_steps(), [STEP], entry_bound=6 * TGAS),
    "nested_ok": Flow("nested_ok", nested_steps(False), [(60 * TGAS, 1 * TGAS)]),
    "nested_fails": Flow("nested_fails", nested_steps(True), [(60 * TGAS, 1 * TGAS)]),
}


def dapp_go(ctx, a):  # an ordinary contract calling a flow and checking its result in a callback
    p = ctx.call("exchange", a["flow"], a.get("args", {}), static=a["gas"])
    ctx.call("dapp", "on_result", {}, static=5 * TGAS, after=p)

def dapp_on_result(ctx, a):
    ctx.state["seen"] = ctx.results()[0]


def make_runtime(extra_flows=()):
    exchange, vault = {}, {}
    for f in list(FLOWS.values()) + list(extra_flows):
        install(exchange, f)
    for f in VAULT_FLOWS.values():
        install(vault, f)
    rt = Runtime({"ft": FT, "exchange": exchange, "vault": vault,
                  "dapp": {"go": dapp_go, "on_result": dapp_on_result}})
    rt.state = {"exchange": {"bal": {"alice": 100}}, "ft": {}, "vault": {}, "dapp": {}}
    return rt


def tx(rt, flow, args=None, gas=None):
    f = FLOWS.get(flow) if isinstance(flow, str) else flow
    rid = rt.submit("exchange", f.name, args or {"user": "alice", "amount": 40},
                    gas if gas is not None else f.entry_budget())
    return rid


def final(rt, rid):
    res = rt.result_of(rid)
    return ("ok", res[1]) if res[0] == "ok" else ("failed",)


def common_checks(rt):
    problems = []
    if any(r.result is None for r in rt.receipts.values()):
        problems.append("receipts left pending")
    if rt.state.get("exchange", {}).get("locks"):
        problems.append(f"locks left held: {rt.state['exchange']['locks']}")
    over = [r for r in rt.receipts.values() if r.gas > MAX_PREPAID]
    if over:
        problems.append("a receipt was attached more than the prepaid gas cap")
    oog_fin = [r for r in rt.receipts.values() if "finalize" in r.method and r.result[0] == "failed"]
    if oog_fin:
        problems.append(f"a finalizer failed: {oog_fin[0].result[1]}")
    return problems


def stats(rt, rid):
    t = rt._tail(rid)
    fins = [r for _, r in rt.trace if "finalize" in r.method]
    unwind = 0
    for _, r in reversed(rt.trace):          # finalizers that ran back-to-back at the end
        if "finalize" in r.method or "reject" in r.method:
            unwind += 1
        else:
            break
    return (f"{len(rt.receipts)} receipts, settled in block {t.done_block}, "
            f"{len(fins)} finalizers, {unwind} unwinding receipts at the end, "
            f"{sum(r.burnt for r in rt.receipts.values()) / TGAS:.1f} Tgas burnt")


RESULTS = []

def scenario(name, expect):
    def wrap(fn):
        rt = make_runtime(getattr(fn, "extra", ()))
        try:
            rid, checks = fn(rt)
            rt.run()
            got = final(rt, rid)
            problems = [] if got == expect else [f"caller saw {got}, expected {expect}"]
            problems += [c for c in checks(rt) if c] + common_checks(rt)
            RESULTS.append((name, not problems, stats(rt, rid), problems))
        except AssertionError as e:
            RESULTS.append((name, False, "", [f"invariant violated: {e}"]))
        return fn
    return wrap


exch = lambda rt: rt.state["exchange"]
alice = lambda rt: exch(rt)["bal"]["alice"]


@scenario("1. Three sequential calls succeed", ("ok", 6))
def _(rt):
    return tx(rt, "three"), lambda rt: []

@scenario("2. Transfer reverts: else branch refunds, caller sees failure", ("failed",))
def _(rt):
    return tx(rt, "withdraw_revert"), lambda rt: [None if alice(rt) == 100 else f"balance {alice(rt)}, refund lost"]

@scenario("3. Panic after a successful transfer: debit stands, lock released, no refund", ("failed",))
def _(rt):
    return tx(rt, "withdraw_panic_after"), lambda rt: [
        None if alice(rt) == 60 else f"balance {alice(rt)}",
        None if rt.state["ft"].get("sent") == [40] else "transfer not recorded"]

@scenario("4. Panic inside the else branch (documented exposure): refund lost", ("failed",))
def _(rt):
    return tx(rt, "withdraw_panic_in_else"), lambda rt: [
        None if alice(rt) == 60 else f"balance {alice(rt)} (expected the documented loss: 60)"]

@scenario("5. Tail call (forward) succeeds: caller gets the callee's value", ("ok", 10))
def _(rt):
    return tx(rt, "forward_ok"), lambda rt: []

@scenario("6. Tail call (forward) reverts: caller sees failure", ("failed",))
def _(rt):
    return tx(rt, "forward_revert"), lambda rt: []

@scenario("7. join!: one call reverts, the step sees both results", ("ok", [7, "Reverted"]))
def _(rt):
    return tx(rt, "join"), lambda rt: []

@scenario("8. Step 0 returns Err: whole transaction reverts, nothing scheduled", ("failed",))
def _(rt):
    rid = tx(rt, "withdraw", {"user": "alice", "amount": 500})
    return rid, lambda rt: [None if len(rt.receipts) == 1 else f"{len(rt.receipts)} receipts created",
                            None if alice(rt) == 100 else "state changed"]

@scenario("9. Underfunded transaction: rejected up front, before any side effect", ("failed",))
def _(rt):
    rid = tx(rt, "withdraw", gas=FLOWS["withdraw"].entry_budget() - 1)
    return rid, lambda rt: [None if alice(rt) == 100 and len(rt.receipts) == 1 else "side effects happened"]

@scenario("10. Resume step exceeds its gas bound: treated as a panic, lock released", ("failed",))
def _(rt):
    return tx(rt, "resume_oog"), lambda rt: []

@scenario("11. Callee runs out of its own gas: seen as Reverted, refund runs", ("failed",))
def _(rt):
    return tx(rt, "callee_oog"), lambda rt: [None if alice(rt) == 100 else f"balance {alice(rt)}"]

@scenario("12. Callee returns its own promise chain: resume waits for its tail", ("ok", 42))
def _(rt):
    return tx(rt, "chain"), lambda rt: []

@scenario("13. Detached call alongside an awaited one", ("ok", 3))
def _(rt):
    rid = tx(rt, "detach", gas=FLOWS["detach"].entry_budget() + 10 * TGAS)
    return rid, lambda rt: [None if rt.state["ft"].get("sent") == [1] else "detached call did not run"]

@scenario("14. Flow awaiting another contract's flow (inner succeeds)", ("ok", "inner ok"))
def _(rt):
    return tx(rt, "nested_ok"), lambda rt: []

@scenario("15. Flow awaiting another contract's flow (inner fails): seen as Reverted", ("ok", "inner Reverted"))
def _(rt):
    return tx(rt, "nested_fails"), lambda rt: []

@scenario("16. Ordinary contract awaits a flow: callback sees the final value", ("ok", None))
def _(rt):
    rid = rt.submit("dapp", "go", {"flow": "three", "gas": FLOWS["three"].entry_budget()}, 200 * TGAS)
    return rid, lambda rt: [None if rt.state["dapp"].get("seen") == ("ok", 6) else f"callback saw {rt.state['dapp'].get('seen')}"]

@scenario("17. Ordinary contract awaits a failing flow: callback sees failure", ("ok", None))
def _(rt):
    rid = rt.submit("dapp", "go", {"flow": "withdraw_revert", "args": {"user": "alice", "amount": 40},
                                   "gas": FLOWS["withdraw_revert"].entry_budget()}, 200 * TGAS)
    return rid, lambda rt: [None if rt.state["dapp"].get("seen", ("?",))[0] == "failed" else f"callback saw {rt.state['dapp'].get('seen')}"]

@scenario("18. Two flows contend for one lock in the same block", ("ok", 40))
def _(rt):
    a = tx(rt, "withdraw_locked")
    b = tx(rt, "withdraw_locked")
    def checks(rt):
        return [None if final(rt, b) == ("failed",) else "second flow was not refused",
                None if alice(rt) == 60 else f"balance {alice(rt)}"]
    return a, checks


# --- fault injection: an inner finalizer fails (must never happen) --------------------
FAULTY = Flow("faulty", three_steps(), [STEP] * 3)


def deep(n):
    f = Flow(f"loop{n}", loop_steps(n), [STEP] * n)
    rt = make_runtime([f])
    need = f.entry_budget()
    if need > MAX_PREPAID:
        return None
    rid = tx(rt, f)
    rt.run()
    return rt, rid, need


if __name__ == "__main__":
    # scenario 19 needs its flow installed before the run; re-run it properly
    RESULTS[:] = [r for r in RESULTS if not r[0].startswith("19.")]
    rt = make_runtime([FAULTY])
    fin = rt.contracts["exchange"]["__flow_faulty_finalize"]
    def broken(ctx, a):
        if not a["outer"]:
            raise Panic("injected finalizer failure")
        return fin(ctx, a)
    rt.contracts["exchange"]["__flow_faulty_finalize"] = broken
    rid = tx(rt, FAULTY)
    rt.run()
    got = final(rt, rid)
    RESULTS.append(("19. Fault injection: an inner finalizer fails (flow had actually succeeded)",
                    got == ("failed",), stats(rt, rid), [] if got == ("failed",) else [f"caller saw {got}"]))

    width = max(len(n) for n, *_ in RESULTS)
    for name, ok, st, problems in RESULTS:
        print(f"{'PASS' if ok else 'FAIL'}  {name}")
        print(f"      {st}")
        for p in problems:
            print(f"      ! {p}")

    print("\nDepth: N sequential awaits (each step: 5 Tgas call, 1 Tgas resume bound)")
    last = None
    for n in range(1, 200):
        r = deep(n)
        if r is None:
            break
        last = (n, r)
        if n in (1, 3, 5, 10):
            rt, rid, need = r
            print(f"  N={n:<3} needs {need / TGAS:6.1f} Tgas prepaid; {stats(rt, rid)}; "
                  f"result {final(rt, rid)}; max forwarding hops {rt.max_fwd_hops}")
    n, (rt, rid, need) = last
    print(f"  N={n:<3} needs {need / TGAS:6.1f} Tgas prepaid (largest N under the 1 PGas cap); "
          f"{stats(rt, rid)}; result {final(rt, rid)}; problems {common_checks(rt)}")
