//! Unprofiled flows (ADR 0007): no lockfile bounds; calls get the gas their
//! settings ask for, and resume steps share unused gas with them.
// This contract has no recorded or declared code size: its budgets include
// the 4 MiB fallback near-flow warns about.
#![allow(deprecated)]

use near_flow::FlowTester;
use near_sdk::test_utils::VMContextBuilder;
use near_sdk::{AccountId, Gas, PanicOnDefault, near, testing_env};

#[near_flow::ext(ext_svc)]
pub trait Svc {
    fn get(&self, key: String) -> u64;

    /// Needs 15 Tgas, more than it uses.
    #[reserve_gas(Gas::from_tgas(15))]
    fn demanding(&self) -> u64;

    /// A receiver hook: its caller supplies its gas.
    #[exact_gas(Gas::from_gas(0))]
    fn on_notify(&mut self, msg: String) -> u64;
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct Unprofiled {}

#[near_flow::flow(unprofiled)]
#[near]
impl Unprofiled {
    #[init]
    pub fn new() -> Self {
        Self {}
    }

    pub async fn read(&mut self, svc: AccountId) -> u64 {
        let v = ext_svc::ext_awaitable(svc).get("k".into()).exact_gas(Gas::from_tgas(5)).await;
        v.ok().and_then(|r| r.ok()).unwrap_or(0)
    }

    /// `demanding`, with the interface's floor, `extra` more and `exact`.
    pub async fn demand(&mut self, svc: AccountId, extra: Option<u64>, exact: Option<u64>) -> u64 {
        let mut call = ext_svc::ext_awaitable(svc).demanding();
        if let Some(tgas) = extra {
            call = call.reserve_gas(Gas::from_tgas(tgas));
        }
        if let Some(tgas) = exact {
            call = call.exact_gas(Gas::from_tgas(tgas));
        }
        call.await.ok().and_then(|r| r.ok()).unwrap_or(0)
    }

    /// `on_notify`, with the interface's exact 0, `floor` and `exact`.
    pub async fn notify(&mut self, svc: AccountId, floor: Option<u64>, exact: Option<u64>) -> u64 {
        let mut call = ext_svc::ext_awaitable(svc).on_notify("hi".into());
        if let Some(tgas) = floor {
            call = call.reserve_gas(Gas::from_tgas(tgas));
        }
        if let Some(tgas) = exact {
            call = call.exact_gas(Gas::from_tgas(tgas));
        }
        call.await.ok().and_then(|r| r.ok()).unwrap_or(0)
    }

    /// Settings are runtime values, written anywhere.
    pub async fn reserved(&mut self, svc: AccountId, tgas: u64) -> u64 {
        let call = ext_svc::ext_awaitable(svc).get("k".into());
        let call = if tgas > 0 { call.reserve_gas(Gas::from_tgas(tgas)) } else { call };
        call.await.ok().and_then(|r| r.ok()).unwrap_or(0)
    }
}

/// One unprofiled flow among profiled ones (in its own module: one contract
/// state per module). `common` is never profiled here, so its gap warning
/// is expected.
#[allow(deprecated, dead_code)]
mod mixed {
    use super::ext_svc;
    use near_sdk::{AccountId, Gas, PanicOnDefault, near};

    #[near(contract_state)]
    #[derive(PanicOnDefault)]
    pub struct Mixed {}

    #[near_flow::flow]
    #[near]
    impl Mixed {
        #[init]
        pub fn new() -> Self {
            Self {}
        }

        /// Not reached by any profiled test: it declares what it needs.
        #[flow(unprofiled, min_prepaid_gas = Gas::from_tgas(120))]
        pub async fn rare(&mut self, svc: AccountId) -> u64 {
            ext_svc::ext_awaitable(svc).get("k".into()).await.ok().and_then(|r| r.ok()).unwrap_or(0)
        }

        pub async fn common(&mut self, svc: AccountId) -> u64 {
            ext_svc::ext_awaitable(svc).get("k".into()).await.ok().and_then(|r| r.ok()).unwrap_or(0)
        }
    }

    const _: () = assert!(Mixed::__FLOW_RARE_META.unprofiled && !Mixed::__FLOW_COMMON_META.unprofiled);

    /// An unprofiled flow's resume receipts share unused gas; a profiled
    /// flow's don't need to, and leave it to the calls.
    #[test]
    fn unprofiled_resume_steps_share_unused_gas() {
        use near_flow::config::{RESUME_WEIGHT, UNPROFILED_RESUME_WEIGHT};
        assert_eq!(Mixed::__FLOW_RARE_META.resume_weight(), UNPROFILED_RESUME_WEIGHT);
        assert_eq!(Mixed::__FLOW_COMMON_META.resume_weight(), RESUME_WEIGHT);
    }
}
use mixed::Mixed;

fn context(prepaid: u64) {
    testing_env!(
        VMContextBuilder::new()
            .current_account_id("contract.near".parse().unwrap())
            .predecessor_account_id("user.near".parse().unwrap())
            .prepaid_gas(Gas::from_tgas(prepaid))
            .build()
    );
}

fn tester(prepaid: u64) -> FlowTester<Unprofiled> {
    context(prepaid);
    FlowTester::new(Unprofiled::new())
}

fn mixed(prepaid: u64) -> FlowTester<Mixed> {
    context(prepaid);
    FlowTester::new(Mixed::new())
}

fn svc() -> AccountId {
    "svc.near".parse().unwrap()
}

#[test]
fn calls_get_their_own_settings() {
    let mut t = tester(300);
    let run = t.start(|c| c.read(svc()));
    assert_eq!(run.pending_calls()[0].static_gas, Gas::from_tgas(5).as_gas());
    let run = t.start(|c| c.reserved(svc(), 7));
    assert_eq!(run.pending_calls()[0].static_gas, Gas::from_tgas(7).as_gas(), "a floor from an argument");
    let run = t.start(|c| c.reserved(svc(), 0));
    assert_eq!(run.pending_calls()[0].static_gas, 0, "no setting: the call lives on its share of unused gas");
    assert_eq!(run.pending_calls()[0].gas_weight, 1);
}

/// An interface method's `#[reserve_gas]` starts each call with that floor: it
/// adds up with the call site's, and `exact_gas` wins over both.
#[test]
fn an_interface_floor_is_a_call_floor() {
    let mut t = tester(300);
    let run = t.start(|c| c.demand(svc(), None, None));
    assert_eq!(run.pending_calls()[0].static_gas, Gas::from_tgas(15).as_gas());
    let run = t.start(|c| c.demand(svc(), Some(5), None));
    assert_eq!(run.pending_calls()[0].static_gas, Gas::from_tgas(20).as_gas(), "floors add up");
    let run = t.start(|c| c.demand(svc(), Some(5), Some(3)));
    assert_eq!(run.pending_calls()[0].static_gas, Gas::from_tgas(3).as_gas(), "exact gas wins");
}

/// An interface method's `#[exact_gas]` starts each call with that exact
/// setting: a floor at the call site doesn't change it, and the call site's
/// own `exact_gas`, the last, wins.
#[test]
fn an_interface_exact_setting_is_a_call_exact_setting() {
    let mut t = tester(300);
    let run = t.start(|c| c.notify(svc(), None, None));
    let call = &run.pending_calls()[0];
    assert_eq!((call.static_gas, call.gas_weight), (0, 1), "the call lives on its share of unused gas");
    let run = t.start(|c| c.notify(svc(), Some(5), None));
    assert_eq!(run.pending_calls()[0].static_gas, 0, "exact wins over a floor");
    let run = t.start(|c| c.notify(svc(), None, Some(3)));
    assert_eq!(run.pending_calls()[0].static_gas, Gas::from_tgas(3).as_gas(), "the call site's wins");
}

/// Without a declared minimum, the entry checks for the defaults (entry 10,
/// resume 10, finalizer 8, and 4.8 each for reject and `__flow_note`, loading a
/// contract of the 4 MiB the protocol allows), the receipts'
/// fees (6.1 Tgas), and the sizes the budget charges: 0.4 Tgas (the flow's
/// outcome, the state's length, the continuation). The call's arguments
/// are charged as it's scheduled, at what it sends: its `String` key would
/// be 25.1 Tgas at the default 64 KiB cap. A minimum, not what the flow
/// will use.
#[test]
#[should_panic(
    expected = "needs at least 44.9 Tgas of prepaid gas (44851582830680 gas), up to 69.8 Tgas (69763191507032 gas)"
)]
fn the_default_budget_is_a_minimum() {
    tester(20).start(|c| c.read(svc()));
}

#[test]
#[should_panic(expected = "flow `rare` needs at least 120.0 Tgas of prepaid gas")]
fn a_declared_minimum_raises_the_check() {
    mixed(100).start(|c| c.rare(svc()));
}

#[test]
fn a_declared_minimum_is_enough() {
    let mut t = mixed(120);
    let run = t.start(|c| c.rare(svc()));
    assert_eq!(run.pending_calls().len(), 1);
}

/// `#[flow(unprofiled)]` covers every flow in the impl block.
const _: () = assert!(Unprofiled::__FLOW_READ_META.unprofiled && Unprofiled::__FLOW_RESERVED_META.unprofiled);
