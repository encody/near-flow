//! `ft_transfer_call` as a flow, run natively with `FlowTester`: the
//! receiver's answer is whatever each test resolves the call with.

use near_flow::{FlowRun, FlowTester, Unreadable};
use near_flow_example_fungible_token::Token;
use near_flow_ext_nep::ft::FungibleTokenMetadata;
use near_sdk::json_types::U128;
use near_sdk::serde_json::json;
use near_sdk::test_utils::VMContextBuilder;
use near_sdk::{AccountId, NearToken, testing_env};

fn acc(s: &str) -> AccountId {
    s.parse().unwrap()
}
fn token() -> AccountId {
    acc("token.near")
}
fn alice() -> AccountId {
    acc("alice.near")
}
fn dex() -> AccountId {
    acc("dex.near")
}
fn carol() -> AccountId {
    acc("carol.near")
}

/// `caller` calls the token, attaching `yocto`.
fn as_caller(caller: &AccountId, yocto: u128) {
    testing_env!(
        VMContextBuilder::new()
            .current_account_id(token())
            .predecessor_account_id(caller.clone())
            .signer_account_id(caller.clone())
            .attached_deposit(NearToken::from_yoctonear(yocto))
            .account_balance(NearToken::from_near(100))
            .build()
    );
}

fn metadata() -> FungibleTokenMetadata {
    FungibleTokenMetadata {
        spec: "ft-1.0.0".try_into().unwrap(),
        name: "Example".try_into().unwrap(),
        symbol: "EX".try_into().unwrap(),
        icon: None,
        reference: None,
        reference_hash: None,
        decimals: 24,
    }
}

/// Alice holds 100; the dex and carol are registered.
fn setup() -> FlowTester<Token> {
    as_caller(&token(), 0);
    let mut t = Token::new(alice(), U128(100), metadata());
    let cost = t.storage_balance_bounds().min.0;
    for account in [dex(), carol()] {
        as_caller(&account, cost);
        t.storage_deposit(None, None);
    }
    as_caller(&alice(), 1);
    FlowTester::new(t)
}

fn balance(t: &FlowTester<Token>, account: AccountId) -> u128 {
    t.contract().ft_balance_of(account).0
}

fn transfer_call(t: &mut FlowTester<Token>, amount: u128) -> FlowRun<Token> {
    t.start(|c| c.ft_transfer_call(dex(), U128(amount), None, "deposit".try_into().unwrap()))
}

#[test]
fn the_receiver_keeps_what_it_uses() {
    let mut t = setup();
    let run = transfer_call(&mut t, 60);
    // Step 0 transferred and called the receiver.
    assert_eq!((balance(&t, alice()), balance(&t, dex())), (40, 60));
    let call = &run.pending_calls()[0];
    assert_eq!((call.receiver_id.clone(), call.method.as_str()), (dex(), "ft_on_transfer"));
    assert_eq!(call.args_json(), json!({ "sender_id": "alice.near", "amount": "60", "msg": "deposit" }));

    run.resolve(0, Ok(json!("15"))); // 15 unused
    t.settle();
    assert_eq!(run.result::<U128>(), Some(U128(45)));
    assert_eq!((balance(&t, alice()), balance(&t, dex())), (55, 45));
}

#[test]
fn a_reverted_receiver_is_refunded_in_full() {
    let mut t = setup();
    let run = transfer_call(&mut t, 60);
    run.revert(0);
    t.settle();
    assert_eq!(run.result::<U128>(), Some(U128(0)));
    assert_eq!((balance(&t, alice()), balance(&t, dex())), (100, 0));
}

#[test]
fn an_unreadable_answer_is_refunded_in_full() {
    let mut t = setup();
    let run = transfer_call(&mut t, 60);
    run.resolve_unreadable(0, Unreadable::Undecodable { len: 4 });
    t.settle();
    assert_eq!(run.result::<U128>(), Some(U128(0)));
    assert_eq!(balance(&t, alice()), 100);
}

#[test]
fn unused_is_capped_at_the_amount() {
    let mut t = setup();
    let run = transfer_call(&mut t, 60);
    run.resolve(0, Ok(json!("1000")));
    t.settle();
    assert_eq!(run.result::<U128>(), Some(U128(0)));
    assert_eq!((balance(&t, alice()), balance(&t, dex())), (100, 0));
}

#[test]
fn the_refund_is_what_the_receiver_still_holds() {
    let mut t = setup();
    let run = transfer_call(&mut t, 60);
    // While `ft_on_transfer` runs, the dex passes 50 on to carol.
    as_caller(&dex(), 1);
    let (_, none) = t.interleave(|c| c.ft_transfer(carol(), U128(50), None));
    assert!(none.is_none());
    run.revert(0);
    t.settle();
    // Only 10 could come back: the dex kept 50, in effect.
    assert_eq!(run.result::<U128>(), Some(U128(50)));
    assert_eq!((balance(&t, alice()), balance(&t, dex()), balance(&t, carol())), (50, 0, 50));
}

#[test]
fn a_refund_to_an_unregistered_sender_is_burned() {
    let mut t = setup();
    let run = transfer_call(&mut t, 60);
    as_caller(&alice(), 1);
    let (unregistered, _) = t.interleave(|c| c.storage_unregister(Some(true)));
    assert_eq!(unregistered, Some(true), "alice burned her remaining 40");
    run.revert(0);
    t.settle();
    assert_eq!(run.result::<U128>(), Some(U128(0)));
    assert_eq!(balance(&t, dex()), 0);
    assert_eq!(t.contract().ft_total_supply(), U128(0), "the 60 refunded were burned too");
}

/// A panic in the first step fails the transaction, as in a plain method.
#[test]
#[should_panic(expected = "Requires attached deposit of exactly 1 yoctoNEAR")]
fn it_needs_one_yocto() {
    let mut t = setup();
    as_caller(&alice(), 0);
    transfer_call(&mut t, 60);
}

#[test]
#[should_panic(expected = "The account nobody.near is not registered")]
fn an_unregistered_receiver_is_refused() {
    let mut t = setup();
    t.start(|c| c.ft_transfer_call(acc("nobody.near"), U128(10), None, "".try_into().unwrap()));
}

#[test]
fn ft_transfer_moves_tokens_and_logs_an_event() {
    let mut t = setup();
    t.contract_mut().ft_transfer(carol(), U128(30), Some("thanks".try_into().unwrap()));
    assert_eq!((balance(&t, alice()), balance(&t, carol())), (70, 30));
    let logs = near_sdk::test_utils::get_logs();
    let event: near_sdk::serde_json::Value =
        near_sdk::serde_json::from_str(logs.last().unwrap().strip_prefix("EVENT_JSON:").unwrap()).unwrap();
    assert_eq!(
        event,
        json!({ "standard": "nep141", "version": "1.0.0", "event": "ft_transfer",
                "data": [{ "old_owner_id": "alice.near", "new_owner_id": "carol.near", "amount": "30", "memo": "thanks" }] })
    );
}
