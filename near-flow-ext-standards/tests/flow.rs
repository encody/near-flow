//! A flow awaiting the standards' interfaces.

// No `flow-gas.lock` here, so every flow warns of its gaps.
#![allow(deprecated)]

use near_flow::prelude::*;
use near_flow::FlowTester;
use near_flow_ext_standards::ft::ext_ft_core;
use near_flow_ext_standards::mt::{ext_mt_core, Batch};
use near_flow_ext_standards::TokenId;
use near_sdk::json_types::U128;
use near_sdk::serde_json::json;
use near_sdk::test_utils::VMContextBuilder;
use near_sdk::{near, testing_env, AccountId, PanicOnDefault};

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct Router {}

#[near_flow::flow]
#[near]
impl Router {
    #[init]
    pub fn new() -> Self {
        Self {}
    }

    /// Sends `amount` of an FT with a message, then the same amount of a
    /// multi token on someone's approval; resolves to what each receiver
    /// kept.
    pub async fn route(
        &mut self,
        ft: AccountId,
        mt: AccountId,
        to: AccountId,
        amount: U128,
    ) -> (U128, Batch<U128>) {
        let Ok(Ok(kept)) = ext_ft_core::ext_awaitable(ft)
            .ft_transfer_call(to.clone(), amount, None, "swap".try_into().unwrap())
            .deposit(ONE_YOCTO)
            .await
        else {
            return (U128(0), Batch::new());
        };
        let token: TokenId = "gold".try_into().unwrap();
        let approval = ("alice.near".parse().unwrap(), 7);
        let Ok(Ok(kept_mt)) = ext_mt_core::ext_awaitable(mt)
            .mt_transfer_call(to, token, amount, Some(approval), None, "swap".try_into().unwrap())
            .deposit(ONE_YOCTO)
            .await
        else {
            return (kept, Batch::new());
        };
        (kept, kept_mt)
    }
}

fn account(name: &str) -> AccountId {
    name.parse().unwrap()
}

#[test]
fn a_flow_awaits_standard_calls() {
    testing_env!(VMContextBuilder::new().current_account_id(account("router.near")).build());
    let mut t = FlowTester::new(Router::new());
    let run = t.start(|c| c.route(account("ft.near"), account("mt.near"), account("pool.near"), U128(5)));

    let call = &run.pending_calls()[0];
    assert_eq!((call.method.as_str(), call.deposit), ("ft_transfer_call", 1));
    assert_eq!(
        call.args_json(),
        json!({ "receiver_id": "pool.near", "amount": "5", "memo": null, "msg": "swap" })
    );
    run.resolve(0, Ok(json!("5")));
    t.settle();

    let call = &run.pending_calls()[0];
    assert_eq!(call.method, "mt_transfer_call");
    assert_eq!(
        call.args_json(),
        json!({
            "receiver_id": "pool.near", "token_id": "gold", "amount": "5",
            "approval": ["alice.near", 7], "memo": null, "msg": "swap",
        })
    );
    run.resolve(0, Ok(json!(["3"])));
    t.settle();
    let (kept, kept_mt) = run.result::<(U128, Batch<U128>)>().unwrap();
    assert_eq!((kept, kept_mt.to_vec()), (U128(5), vec![U128(3)]));
}
