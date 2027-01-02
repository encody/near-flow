//! Size caps (ADR 0002, C): every size the budget charges is a ceiling.
//! Arguments or a continuation over theirs fail the flow; a result is read at
//! most at its own, whatever cap the call sets.
// This contract has no recorded or declared code size, and its budgets are
// pinned with the 4 MiB fallback near-flow warns about.
#![allow(deprecated)]

use near_flow::{BoundedString, FlowTester};
use near_sdk::test_utils::VMContextBuilder;
use near_sdk::{AccountId, Gas, PanicOnDefault, near, testing_env};

#[near_flow::ext(ext_svc)]
pub trait Svc {
    fn get(&self, key: String) -> u64;
    fn name(&self) -> String;
    fn get_bounded(&self, key: BoundedString<16>) -> u64;
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct Caps {}

#[near_flow::flow(unprofiled, max_args_len = 32, max_continuation_len = 4096)]
#[near]
impl Caps {
    #[init]
    pub fn new() -> Self {
        Self {}
    }

    /// Reads `key`, whose type has no bound.
    pub async fn read(&mut self, svc: AccountId, key: String) -> String {
        let r = ext_svc::ext_awaitable(svc).get(key).reserve_gas(Gas::from_tgas(5)).await;
        if r.is_err() {
            return "reverted".to_owned();
        }
        "read".to_owned()
    }

    /// Detaches a read of `key`.
    pub async fn detach_read(&mut self, svc: AccountId, key: String) {
        ext_svc::ext_awaitable(svc).get(key).reserve_gas(Gas::from_tgas(5)).detach();
    }

    /// Carries `note` without a bound.
    pub async fn carry(&mut self, svc: AccountId, #[flow(unbounded)] note: String) -> String {
        let _ = ext_svc::ext_awaitable(svc).get("k".into()).reserve_gas(Gas::from_tgas(5)).await;
        note
    }

    /// A result cap above the one the budget charged, for a result type
    /// with no bound.
    pub async fn wide(&mut self, svc: AccountId, cap: u64) -> String {
        let r = ext_svc::ext_awaitable(svc)
            .name()
            .reserve_gas(Gas::from_tgas(5))
            .max_result_len(cap as usize)
            .await;
        r.ok().and_then(Result::ok).unwrap_or_default()
    }

    /// Awaits a result with no bound, at the default 16 KiB cap.
    pub async fn named(&mut self, svc: AccountId) -> String {
        let r = ext_svc::ext_awaitable(svc).name().reserve_gas(Gas::from_tgas(5)).await;
        r.ok().and_then(Result::ok).unwrap_or_default()
    }

    /// Bounded argument and result types: charged at their bounds.
    pub async fn bounded(&mut self, svc: AccountId, key: BoundedString<16>) -> u64 {
        let r = ext_svc::ext_awaitable(svc).get_bounded(key).exact_gas(Gas::from_tgas(5)).await;
        r.ok().and_then(Result::ok).unwrap_or(0)
    }
}

fn tester() -> FlowTester<Caps> {
    testing_env!(
        VMContextBuilder::new()
            .current_account_id("caps.near".parse().unwrap())
            .predecessor_account_id("user.near".parse().unwrap())
            .prepaid_gas(Gas::from_tgas(300))
            .build()
    );
    FlowTester::new(Caps::new())
}

fn svc() -> AccountId {
    "svc.near".parse().unwrap()
}

#[test]
#[should_panic(
    expected = "the call to svc.near get has 50 bytes of arguments, over the 32 its budget charged"
)]
fn awaited_arguments_over_their_cap_fail_the_flow() {
    tester().start(|c| c.read(svc(), "k".repeat(40)));
}

#[test]
#[should_panic(
    expected = "the call to svc.near get has 50 bytes of arguments, over the 32 its budget charged"
)]
fn detached_arguments_over_their_cap_fail_the_flow() {
    tester().start(|c| c.detach_read(svc(), "k".repeat(40)));
}

#[test]
fn arguments_under_their_cap_are_sent() {
    let run = tester().start(|c| c.read(svc(), "k".into()));
    assert_eq!(run.pending_calls().len(), 1);
}

#[test]
fn an_unbounded_continuation_under_its_cap_is_sent() {
    let run = tester().start(|c| c.carry(svc(), "n".repeat(10)));
    assert_eq!(run.pending_calls().len(), 1);
}

#[test]
#[should_panic(expected = "what it carries into step 1 is 5160 bytes, over the 4096 its budget charged")]
fn an_unbounded_continuation_over_its_cap_fails_the_flow() {
    tester().start(|c| c.carry(svc(), "n".repeat(5000)));
}

#[test]
fn a_result_cap_above_its_charge_reads_at_the_charge() {
    let mut t = tester();
    let run = t.start(|c| c.wide(svc(), 32 * 1024));
    run.resolve_raw(0, near_flow::RawResult::Successful(b"\"x\"".to_vec()));
    t.settle();
    assert_eq!(run.result::<String>().as_deref(), Some("x"));
    let run = t.start(|c| c.wide(svc(), 32 * 1024));
    let long = serde_json::to_vec(&"n".repeat(16 * 1024)).unwrap();
    run.resolve_raw(0, near_flow::RawResult::Successful(long));
    t.settle();
    assert_eq!(run.result::<String>().as_deref(), Some(""), "too long at the charged 16 KiB");
}

/// Before step 0 runs, the entry checks everything but the calls' arguments.
const BEFORE_STEP_0: u64 = 44929729661888;

fn with_prepaid(gas: u64) -> FlowTester<Caps> {
    let t = tester();
    testing_env!(
        VMContextBuilder::new()
            .current_account_id("caps.near".parse().unwrap())
            .predecessor_account_id("user.near".parse().unwrap())
            .prepaid_gas(Gas::from_gas(gas))
            .build()
    );
    t
}

#[test]
#[should_panic(expected = "needs at least 44.9 Tgas of prepaid gas (44929729661888 gas), up to 44.9 Tgas \
                           (44941893533312 gas) with the arguments of the calls it makes first, got 20.0 Tgas")]
fn bounded_interfaces_are_charged_at_their_bounds() {
    // An unprofiled flow's 43.7 Tgas of defaults and receipt fees, then 0.6
    // Tgas by size: the call's result at its type's bound (a `u64`, 20), the
    // continuation's trace fields, the flow's parameters at their bound (in
    // a wasm build, at their length) and its outcome (a `u64`, or an error
    // line), and reading the (empty) state. `unprofiled_gas`'s flow, with a
    // `String` key under the default 64 KiB cap, is charged more.
    with_prepaid(Gas::from_tgas(20).as_gas())
        .start(|c| c.bounded(svc(), BoundedString::try_from("k").unwrap()));
}

/// A call step 0 schedules is charged its arguments at what it sends, when
/// it's scheduled: at most their bound (`{"key":..}` at this contract's
/// 32-byte cap, 12.2 Ggas).
#[test]
fn step_0s_calls_are_charged_their_arguments_as_sent() {
    let start = |key: &str| {
        let mut t = with_prepaid(BEFORE_STEP_0 + 6_000_000_000);
        let key = BoundedString::try_from(key).unwrap();
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            t.start(|c| c.bounded(svc(), key)).is_pending()
        }))
    };
    assert_eq!(start("k").ok(), Some(true), "11 bytes of arguments fit");
    let err = start(&"k".repeat(16)).unwrap_err();
    let msg = err.downcast_ref::<String>().cloned().unwrap_or_default();
    assert!(msg.contains("(44939612807420 gas)"), "26 bytes don't: {msg}");
}

#[test]
fn a_resume_is_reserved_decoding_its_results_at_their_cap() {
    use near_flow::config::prices;
    let run = tester().start(|c| c.named(svc()));
    let decode = 16 * 1024 * prices::JSON_DECODE_BYTE;
    assert!(run.resume_gas().unwrap() > decode, "{} for {decode}", run.resume_gas().unwrap());
}

#[test]
fn a_resume_is_reserved_decoding_its_continuation_at_its_cap() {
    let gas = |n: usize| tester().start(|c| c.carry(svc(), "n".repeat(n))).resume_gas().unwrap();
    assert_eq!(gas(3000), gas(1000), "at the 4096-byte cap, whatever is carried");
}
