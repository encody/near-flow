"""A small model of NEAR receipt execution, used to check near-flow's receipt topology.

What it models (and how it simplifies the real runtime):
- Every function call is a receipt. A receipt executes atomically: if it panics or runs
  out of gas, its state changes and every promise it created are discarded.
- A receipt runs no earlier than the block after it was created, and only after all of
  its input dependencies (`then` / `and`) have results.
- promise_return(p): the receipt's result becomes p's result. Real NEAR does this by
  re-routing the returning receipt's output receivers to p's tail receipt; the model
  follows a forwarding pointer instead (same observable result).
- Gas: each receipt has a fixed amount attached by its creator. Burnt gas is charged per
  receipt; attaching gas to a new receipt deducts it from the creator. Unused gas is
  shared among the receipts created, by weight (NEP-264); weight 0 gets only its static
  amount. Costs below are round numbers, not protocol-exact.
"""
import copy

TGAS = 10**12
FN_CALL_BASE = int(2.5 * TGAS)     # burnt by any function-call receipt
PROMISE_CREATE = int(0.5 * TGAS)   # burnt by the creator per receipt it creates
MAX_PREPAID = 300 * TGAS           # per-transaction cap


class Panic(Exception):
    pass


class OutOfGas(Panic):
    pass


class P:  # a promise handle, local to the receipt that created it
    def __init__(self, kind, **kw):
        self.kind = kind
        self.__dict__.update(kw)
        self.rid = None


class Ctx:
    def __init__(self, rt, r):
        self.rt, self.r = rt, r
        self.burnt, self.created, self.returned = 0, [], None
        self.burn(FN_CALL_BASE)

    def burn(self, g):
        self.burnt += g
        if self.burnt > self.r.gas:
            raise OutOfGas(f"out of gas in {self.r.receiver}.{self.r.method}")

    @property
    def state(self):
        return self.rt.scratch.setdefault(self.r.receiver, {})

    @property
    def me(self):
        return self.r.receiver

    def results(self):
        return [self.rt.result_of(d) for d in self.r.deps]

    def call(self, receiver, method, args=None, static=0, weight=0, after=None):
        self.burn(PROMISE_CREATE)
        p = P("call", receiver=receiver, method=method, args=args or {}, static=static, weight=weight, after=after)
        self.created.append(p)
        return p

    def join(self, *ps):
        return P("and", parts=list(ps))

    def ret(self, p):
        self.returned = p


class Receipt:
    def __init__(self, rid, receiver, method, args, gas, deps, block):
        self.id, self.receiver, self.method, self.args = rid, receiver, method, args
        self.gas, self.deps, self.created_block = gas, deps, block
        self.result = None       # ("ok", v) | ("failed", why) | ("fwd", rid)
        self.done_block = None
        self.burnt = 0


class Runtime:
    def __init__(self, contracts):
        self.contracts = contracts
        self.state = {}
        self.receipts = {}
        self.block = 0
        self.next_id = 1
        self.trace = []
        self.max_fwd_hops = 0

    # --- results -------------------------------------------------------------
    def _tail(self, rid):
        hops = 0
        r = self.receipts[rid]
        while r.result is not None and r.result[0] == "fwd":
            r = self.receipts[r.result[1]]
            hops += 1
        self.max_fwd_hops = max(self.max_fwd_hops, hops)
        return r

    def resolved(self, rid):
        t = self._tail(rid)
        return t.result is not None and t.result[0] != "fwd"

    def result_of(self, rid):
        return self._tail(rid).result

    def resolved_block(self, rid):
        return self._tail(rid).done_block

    # --- submission ----------------------------------------------------------
    def new_receipt(self, receiver, method, args, gas, deps):
        r = Receipt(self.next_id, receiver, method, args, gas, deps, self.block)
        self.receipts[r.id] = r
        self.next_id += 1
        return r

    def submit(self, receiver, method, args, gas):
        assert gas <= MAX_PREPAID, "prepaid gas over the per-transaction cap"
        return self.new_receipt(receiver, method, args, gas, []).id

    # --- execution -----------------------------------------------------------
    def _tails(self, p):
        if p.kind == "and":
            return [t for q in p.parts for t in self._tails(q)]
        return [p.rid]

    def _materialize(self, ctx):
        calls = [p for p in ctx.created if p.kind == "call"]
        static = sum(p.static for p in calls)
        if ctx.burnt + static > ctx.r.gas:
            raise OutOfGas(f"cannot attach {static / TGAS:.1f} Tgas in {ctx.r.receiver}.{ctx.r.method}")
        spare = ctx.r.gas - ctx.burnt - static
        weights = sum(p.weight for p in calls)
        for p in calls:  # creation order guarantees `after` is materialized first
            extra = spare * p.weight // weights if weights else 0
            deps = self._tails(p.after) if p.after is not None else []
            p.rid = self.new_receipt(p.receiver, p.method, p.args, p.static + extra, deps).id

    def _execute(self, r):
        fn = self.contracts[r.receiver][r.method]
        self.scratch = copy.deepcopy(self.state)
        ctx = Ctx(self, r)
        try:
            value = fn(ctx, r.args)
            self._materialize(ctx)
            self.state = self.scratch
            r.result = ("fwd", self._tails(ctx.returned)[0]) if ctx.returned is not None else ("ok", value)
        except Panic as e:
            r.result = ("failed", str(e))
        r.burnt = ctx.burnt
        r.done_block = self.block
        self.trace.append((self.block, r))

    def run(self, max_blocks=1000):
        while self.block < max_blocks:
            pending = [r for r in self.receipts.values() if r.result is None]
            if not pending:
                return
            self.block += 1
            ready = [r for r in pending
                     if r.created_block < self.block
                     and all(self.resolved(d) and self.resolved_block(d) < self.block for d in r.deps)]
            for r in sorted(ready, key=lambda r: r.id):
                self._execute(r)
        raise RuntimeError("did not settle")
