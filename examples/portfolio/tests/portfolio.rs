//! The portfolio's flow, run natively with `FlowTester`: each test answers
//! the balance reads the flow sends.

use near_flow::{BoundedVec, FlowRun, FlowTester, Reverted};
use near_flow_example_portfolio::{Holding, Portfolio, MAX_TOKENS};
use near_sdk::json_types::U128;
use near_sdk::serde_json::json;
use near_sdk::test_utils::VMContextBuilder;
use near_sdk::{testing_env, AccountId};

fn acc(s: &str) -> AccountId {
    s.parse().unwrap()
}

fn tokens(names: &[&str]) -> BoundedVec<AccountId, MAX_TOKENS> {
    names.iter().map(|n| acc(n)).collect::<Vec<_>>().try_into().unwrap()
}

/// Reads alice's holdings in `names`.
fn read(names: &[&str]) -> (FlowTester<Portfolio>, FlowRun<Portfolio>) {
    testing_env!(VMContextBuilder::new()
        .current_account_id(acc("portfolio.near"))
        .predecessor_account_id(acc("alice.near"))
        .build());
    let mut t = FlowTester::new(Portfolio::new());
    let run = t.start(|c| c.holdings(acc("alice.near"), tokens(names)));
    (t, run)
}

fn holding(token: &str, balance: Option<u128>) -> Holding {
    Holding { token: acc(token), balance: balance.map(U128) }
}

#[test]
fn reads_every_token_at_once() {
    let (mut t, run) = read(&["a.near", "b.near", "c.near"]);
    let calls = run.pending_calls();
    assert_eq!(calls.len(), 3, "all three in one step");
    for (call, token) in calls.iter().zip(["a.near", "b.near", "c.near"]) {
        assert_eq!((call.receiver_id.as_str(), call.method.as_str()), (token, "ft_balance_of"));
        assert_eq!(call.args_json(), json!({ "account_id": "alice.near" }));
    }
    run.resolve(0, Ok(json!("10")));
    run.resolve(1, Ok(json!("0")));
    run.resolve(2, Ok(json!("300")));
    t.settle();
    assert_eq!(
        run.result::<Vec<Holding>>(),
        Some(vec![holding("a.near", Some(10)), holding("b.near", Some(0)), holding("c.near", Some(300))])
    );
}

/// A token that reverts, or answers with something that isn't a balance,
/// is reported as `None`; the others still are.
#[test]
fn a_token_that_doesnt_answer_is_none() {
    let (mut t, run) = read(&["a.near", "gone.near", "odd.near"]);
    run.resolve(0, Ok(json!("10")));
    run.resolve(1, Err(Reverted));
    run.resolve(2, Ok(json!({ "not": "a balance" })));
    t.settle();
    assert_eq!(
        run.result::<Vec<Holding>>(),
        Some(vec![holding("a.near", Some(10)), holding("gone.near", None), holding("odd.near", None)])
    );
}

#[test]
fn no_tokens_reads_nothing() {
    let (mut t, run) = read(&[]);
    t.settle();
    assert_eq!(run.result::<Vec<Holding>>(), Some(vec![]));
}

#[test]
fn more_than_the_bound_doesnt_deserialize() {
    let seventeen: Vec<AccountId> = (0..=MAX_TOKENS).map(|i| acc(&format!("t{i}.near"))).collect();
    assert!(BoundedVec::<AccountId, MAX_TOKENS>::try_from(seventeen).is_err());
}
