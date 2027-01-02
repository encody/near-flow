use near_flow::{FlowTester, Reverted, RunOutcome, Unreadable};
use near_flow_example_exchange::Exchange;
use near_sdk::json_types::U128;
use near_sdk::serde_json::json;
use near_sdk::test_utils::VMContextBuilder;
use near_sdk::{AccountId, NearToken, testing_env};

fn acc(s: &str) -> AccountId {
    s.parse().unwrap()
}

fn exchange() -> AccountId {
    acc("exchange.near")
}
fn alice() -> AccountId {
    acc("alice.near")
}
fn token() -> AccountId {
    acc("token.near")
}
fn other_token() -> AccountId {
    acc("other.near")
}

/// Sets the mocked context: `caller` calls the exchange.
fn as_caller(caller: &AccountId) {
    testing_env!(
        VMContextBuilder::new()
            .current_account_id(exchange())
            .predecessor_account_id(caller.clone())
            .signer_account_id(caller.clone())
            .attached_deposit(NearToken::from_yoctonear(0))
            .build()
    );
}

fn setup(balance: u128) -> FlowTester<Exchange> {
    as_caller(&alice());
    let mut c = Exchange::new();
    c.credit_for_test(&alice(), &token(), balance);
    FlowTester::new(c)
}

fn balance(t: &FlowTester<Exchange>) -> u128 {
    t.contract().balance_of(alice(), token()).0
}

#[test]
fn withdraw_succeeds() {
    let mut t = setup(100);
    let run = t.start(|c| c.withdraw(token(), U128(60)));

    // Step 0 debited the balance and scheduled the transfer.
    assert_eq!(balance(&t), 40);
    let calls = run.pending_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].receiver_id, token());
    assert_eq!(calls[0].method, "ft_transfer");
    assert_eq!(calls[0].deposit, 1);
    assert_eq!(calls[0].args_json(), json!({ "receiver_id": "alice.near", "amount": "60", "memo": null }));

    run.succeed(0);
    assert_eq!(t.settle(), 1);
    assert_eq!(run.result::<U128>(), Some(U128(60)));
    assert_eq!(balance(&t), 40);
}

/// The budget breakdown names what the prepaid gas pays for, following the
/// most expensive way on: here, the transfer and the step after it.
#[test]
fn the_budget_breakdown_names_its_terms() {
    let mut t = setup(100);
    let run = t.start(|c| c.withdraw(token(), U128(60)));
    let budget = run.budget();
    assert_eq!((budget.package.as_str(), budget.flow.as_str()), ("near-flow-example-exchange", "withdraw"));
    let top: u64 = budget.lines.iter().filter(|l| l.depth == 0).map(|l| l.gas).sum();
    assert_eq!(top, budget.total, "the top-level terms add up to the budget");
    let labels: Vec<(usize, &str)> = budget.lines.iter().map(|l| (l.depth, l.label.as_str())).collect();
    for line in [
        (0, "the entry receipt"),
        (1, "its code, profiled"),
        (1, "awaiting into step 1"),
        (2, "call 0, profiled"),
        (2, "step 1's resume receipt"),
        (3, "ending the flow here"),
        (0, "`__flow_reject`, if the flow fails"),
    ] {
        assert!(labels.contains(&line), "{line:?} in\n{budget}");
    }
    assert!(budget.to_string().starts_with("flow `withdraw` (near-flow-example-exchange): "), "{budget}");
}

#[test]
fn failed_transfer_is_refunded_by_the_flow() {
    let mut t = setup(100);
    let run = t.start(|c| c.withdraw(token(), U128(60)));
    run.resolve(0, Err(Reverted));
    t.settle();
    // The `else` branch refunded, and the refund committed with the step.
    assert_eq!(run.error().unwrap(), "TransferFailed");
    assert_eq!(balance(&t), 100);
}

#[test]
fn unexpected_return_value_still_counts_as_committed() {
    // `ft_transfer` is declared to return nothing. A value is
    // `Ok(Err(Unreadable))`: the callee committed, `Ok(_)` matches, and the
    // withdrawal is kept.
    let mut t = setup(100);
    let run = t.start(|c| c.withdraw(token(), U128(60)));
    run.resolve_unreadable(0, Unreadable::Undecodable { len: 8 });
    t.settle();
    assert_eq!(run.result::<U128>(), Some(U128(60)));
    assert_eq!(balance(&t), 40);
}

#[test]
fn panic_after_a_successful_transfer_keeps_the_debit() {
    let mut t = setup(100);
    let run = t.start(|c| c.withdraw(token(), U128(100)));
    assert_eq!(balance(&t), 0);
    run.succeed(0);
    t.panic_next_step(); // a bug after a successful transfer
    t.settle();
    assert!(run.is_failed());
    // The tokens really left, so there is no refund.
    assert_eq!(balance(&t), 0);
}

#[test]
fn a_panic_in_the_refunding_step_reverts_the_refund() {
    // The refund lives in the step that panicked, so it reverts with it.
    // This is the window the ADR keeps small by handling the result first.
    let mut t = setup(100);
    let run = t.start(|c| c.withdraw(token(), U128(100)));
    run.revert(0);
    t.panic_next_step();
    t.settle();
    assert!(run.is_failed());
    assert_eq!(balance(&t), 0);
}

#[test]
fn insufficient_balance_fails_in_step_zero() {
    let mut t = setup(10);
    let run = t.start(|c| c.withdraw(token(), U128(60)));
    assert_eq!(run.outcome(), RunOutcome::Failed("InsufficientBalance".into()));
    assert_eq!(balance(&t), 10);
}

#[test]
fn concurrent_withdrawals_see_each_others_debits() {
    let mut t = setup(100);
    let first = t.start(|c| c.withdraw(token(), U128(60)));
    // A second transaction runs between the first flow's steps.
    let (_, second) = t.interleave(|c| c.withdraw(token(), U128(60)));
    assert!(second.unwrap().is_failed(), "the first withdrawal's debit is visible");

    first.revert(0);
    t.settle();
    assert_eq!(balance(&t), 100);

    let third = t.start(|c| c.withdraw(token(), U128(60)));
    assert!(third.is_pending());
    assert_eq!(balance(&t), 40);
}

#[test]
fn checked_withdrawal_awaits_inside_a_branch() {
    // Not enough liquidity: the flow stops after the first await.
    let mut t = setup(100);
    let run = t.start(|c| c.withdraw_checked(token(), U128(60), true));
    assert_eq!(run.pending_calls()[0].method, "ft_balance_of");
    run.resolve(0, Ok(json!("50")));
    t.settle();
    assert_eq!(run.error().unwrap(), "InsufficientLiquidity");
    assert_eq!(balance(&t), 100);

    // Enough liquidity: balance check, then transfer, two steps.
    let run = t.start(|c| c.withdraw_checked(token(), U128(60), true));
    run.resolve(0, Ok(json!("1000")));
    t.settle();
    assert_eq!(run.pending_calls()[0].method, "ft_transfer");
    assert_eq!(balance(&t), 40);
    run.succeed(0);
    t.settle();
    assert_eq!(run.result::<U128>(), Some(U128(60)));

    // Without the check, the branch does not await and the flow goes
    // straight to the transfer (the branches rejoin in the same receipt).
    let run = t.start(|c| c.withdraw_checked(token(), U128(40), false));
    assert_eq!(run.pending_calls()[0].method, "ft_transfer");
    assert_eq!(balance(&t), 0);
    run.revert(0);
    t.settle();
    assert_eq!(run.error().unwrap(), "TransferFailed");
    assert_eq!(balance(&t), 40);
}

#[test]
fn checked_withdrawal_handles_both_error_layers() {
    let mut t = setup(100);
    // Outer layer: the balance query reverted.
    let run = t.start(|c| c.withdraw_checked(token(), U128(60), true));
    run.revert(0);
    t.settle();
    assert_eq!(run.error().unwrap(), "BalanceCheckFailed");

    // Inner layer: it committed, but the answer is unreadable.
    let run = t.start(|c| c.withdraw_checked(token(), U128(60), true));
    run.resolve(0, Ok(json!({ "not": "a number" })));
    t.settle();
    assert_eq!(run.error().unwrap(), "BalanceCheckFailed");
    assert_eq!(balance(&t), 100);
}

#[test]
fn audit_joins_two_calls() {
    let mut t = setup(0);
    let run = t.start(|c| c.audit(token(), other_token()));
    let calls = run.pending_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].receiver_id, token());
    assert_eq!(calls[1].receiver_id, other_token());

    run.resolve(1, Ok(json!("7")));
    run.resolve(0, Ok(json!("5")));
    t.settle();
    assert_eq!(run.result::<(U128, U128)>(), Some((U128(5), U128(7))));
}

#[test]
fn audit_reports_a_failed_join_member() {
    let mut t = setup(0);
    let run = t.start(|c| c.audit(token(), other_token()));
    run.resolve(0, Ok(json!("1")));
    run.revert(1);
    t.settle();
    assert_eq!(run.error().unwrap(), "Reverted");
}

#[test]
fn audit_reports_an_unreadable_member() {
    let mut t = setup(0);
    let run = t.start(|c| c.audit(token(), other_token()));
    run.resolve(0, Ok(json!("1")));
    run.resolve_unreadable(1, Unreadable::TooLong(1 << 20));
    t.settle();
    assert_eq!(run.error().unwrap(), "Unreadable(TooLong(1048576))");
}

#[test]
fn holdings_forwards_the_call() {
    let mut t = setup(0);
    let run = t.start(|c| c.holdings(token()));
    match run.outcome() {
        RunOutcome::Forwarded(call) => {
            assert_eq!(call.method, "ft_balance_of");
            assert_eq!(call.args_json(), json!({ "account_id": "exchange.near" }));
        }
        other => panic!("expected a forward, got {other:?}"),
    }
}

#[test]
fn untyped_promise_made_awaitable_with_returns() {
    let mut t = setup(0);
    let run = t.start(|c| c.holdings_untyped(token()));
    assert_eq!(run.pending_calls()[0].method, "ft_balance_of");
    run.resolve(0, Ok(json!("17")));
    t.settle();
    assert_eq!(run.result::<U128>(), Some(U128(17)));
}

#[test]
fn per_method_result_cap_applies() {
    // `ft_balance_of` is declared with `#[max_result_len(42)]`.
    let mut t = setup(100);
    let run = t.start(|c| c.withdraw_checked(token(), U128(60), true));
    run.resolve(0, Ok(json!("1".repeat(50))));
    t.settle();
    // Unreadable (too long): refused without changing anything.
    assert_eq!(run.error().unwrap(), "BalanceCheckFailed");
    assert_eq!(balance(&t), 100);
}

#[test]
fn awaited_calls_use_near_sdk_encoding_and_settings() {
    let mut t = setup(100);
    let run = t.start(|c| c.withdraw(token(), U128(60)));
    let call = &run.pending_calls()[0];
    assert_eq!(call.deposit, 1);
    // The `reserve_gas`, and returning the call's `()` result (`null`, 4 bytes).
    let result = 4 * near_flow::config::prices::RESULT_SEND_BYTE;
    assert_eq!(call.static_gas, near_sdk::Gas::from_tgas(5).as_gas() + result);
    assert_eq!(call.gas_weight, 1);
}
