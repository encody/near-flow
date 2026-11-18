//! `#[flows(gas = "manual")]`: no lockfile; overrides and floors set the gas.

use near_flow::FlowTester;
use near_sdk::test_utils::VMContextBuilder;
use near_sdk::{near, testing_env, AccountId, Gas, PanicOnDefault};

#[near_flow::ext(ext_svc)]
pub trait Svc {
    fn get(&self, key: String) -> u64;
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct Manual {}

#[near_flow::flows(gas = "manual")]
#[near]
impl Manual {
    #[init]
    pub fn new() -> Self {
        Self {}
    }

    pub async fn read(&mut self, svc: AccountId) -> u64 {
        near_flow::gas_override!(Gas::from_tgas(2));
        let v = ext_svc::ext_awaitable(svc).get("k".into()).gas_override(Gas::from_tgas(5)).await;
        near_flow::gas_override!(Gas::from_tgas(3));
        v.ok().and_then(|r| r.ok()).unwrap_or(0)
    }
}

fn tester(prepaid: u64) -> FlowTester<Manual> {
    testing_env!(VMContextBuilder::new()
        .current_account_id("manual.near".parse().unwrap())
        .predecessor_account_id("user.near".parse().unwrap())
        .prepaid_gas(Gas::from_tgas(prepaid))
        .build());
    FlowTester::new(Manual::new())
}

#[test]
fn overrides_set_the_call_gas() {
    let mut t = tester(300);
    let run = t.start(|c| c.read("svc.near".parse().unwrap()));
    assert_eq!(run.pending_calls()[0].static_gas, Gas::from_tgas(5).as_gas());
}

#[test]
#[should_panic(expected = "needs at least 30.0 Tgas of prepaid gas (30000000000000 gas), got 20.0 Tgas")]
fn overrides_set_the_budget() {
    // Entry 2 + call 5 + resume 3 + default finalizer 8 + reject 3 +
    // `__flow_note` 3, and 1 Tgas for each of the 6 receipts created.
    tester(20).start(|c| c.read("svc.near".parse().unwrap()));
}
