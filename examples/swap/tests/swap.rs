//! The swap's flows, run natively with `FlowTester`: each test resolves the
//! token transfers the flow awaits.

use near_flow::{CallInfo, FlowRun, FlowTester};
use near_flow_example_swap::{Offer, Swap};
use near_sdk::json_types::U128;
use near_sdk::serde_json::json;
use near_sdk::test_utils::VMContextBuilder;
use near_sdk::{AccountId, NearToken, testing_env};

fn acc(s: &str) -> AccountId {
    s.parse().unwrap()
}
fn swap() -> AccountId {
    acc("swap.near")
}
fn alice() -> AccountId {
    acc("alice.near")
}
fn bob() -> AccountId {
    acc("bob.near")
}
fn token_a() -> AccountId {
    acc("a.near")
}
fn token_b() -> AccountId {
    acc("b.near")
}

fn as_caller(caller: &AccountId, yocto: u128) {
    testing_env!(
        VMContextBuilder::new()
            .current_account_id(swap())
            .predecessor_account_id(caller.clone())
            .attached_deposit(NearToken::from_yoctonear(yocto))
            .build()
    );
}

/// `sender` sends `amount` of `token` to the swap with `msg`.
fn send(
    t: &mut FlowTester<Swap>,
    token: AccountId,
    sender: AccountId,
    amount: u128,
    msg: &str,
) -> FlowRun<Swap> {
    as_caller(&token, 0);
    t.start(|c| c.ft_on_transfer(sender, U128(amount), msg.try_into().unwrap()))
}

/// Alice has offered 100 A for 50 B: offer 0.
fn setup() -> FlowTester<Swap> {
    as_caller(&swap(), 0);
    let mut t = FlowTester::new(Swap::new());
    let msg = json!({ "make": { "want_token": "b.near", "want_amount": "50" } }).to_string();
    let run = send(&mut t, token_a(), alice(), 100, &msg);
    assert_eq!(run.result::<U128>(), Some(U128(0)), "the offer keeps all 100");
    t
}

fn offer() -> Offer {
    Offer {
        maker: alice(),
        give_token: token_a(),
        give_amount: U128(100),
        want_token: token_b(),
        want_amount: U128(50),
    }
}

fn take_msg(id: u64) -> String {
    json!({ "take": { "offer_id": id } }).to_string()
}

/// Bob sends `amount` of `token` to take offer `id`.
fn take(t: &mut FlowTester<Swap>, token: AccountId, amount: u128, id: u64) -> FlowRun<Swap> {
    send(t, token, bob(), amount, &take_msg(id))
}

/// `call` is a one-yocto `ft_transfer` of `amount` of `token` to `receiver`.
fn assert_ft_transfer(call: &CallInfo, token: AccountId, receiver: &str, amount: &str) {
    assert_eq!((call.receiver_id.clone(), call.method.as_str(), call.deposit), (token, "ft_transfer", 1));
    assert_eq!(call.args_json(), json!({ "receiver_id": receiver, "amount": amount, "memo": null }));
}

#[test]
fn a_take_pays_both_sides() {
    let mut t = setup();
    assert_eq!(t.contract().get_offer(0), Some(offer()));
    let run = take(&mut t, token_b(), 50, 0);
    assert_eq!(t.contract().get_offer(0), None, "off the book while it's taken");

    assert_ft_transfer(&run.pending_calls()[0], token_a(), "bob.near", "100");
    run.succeed(0);
    run.step();

    assert_ft_transfer(&run.pending_calls()[0], token_b(), "alice.near", "50");
    run.succeed(0);
    t.settle();
    assert_eq!(run.result::<U128>(), Some(U128(0)), "bob's 50 are used");
    assert_eq!(t.contract().get_offer(0), None);
}

#[test]
fn if_the_taker_cant_be_paid_the_offer_stands_and_the_payment_goes_back() {
    let mut t = setup();
    let run = take(&mut t, token_b(), 50, 0);
    run.revert(0); // bob isn't registered with token A, say
    t.settle();
    assert_eq!(run.result::<U128>(), Some(U128(50)), "all unused: token B refunds bob");
    assert_eq!(t.contract().get_offer(0), Some(offer()));
}

#[test]
fn if_the_maker_cant_be_paid_the_payment_is_kept_for_them() {
    let mut t = setup();
    let run = take(&mut t, token_b(), 50, 0);
    run.succeed(0);
    run.step();
    run.revert(0); // alice unregistered from token B meanwhile
    t.settle();
    assert_eq!(run.result::<U128>(), Some(U128(0)), "bob was paid, so his 50 are used");
    assert_eq!(t.contract().claimable(alice(), token_b()), U128(50));

    // Alice claims it.
    as_caller(&alice(), 0);
    let claim = t.start(|c| c.claim(token_b()));
    assert_eq!(claim.pending_calls()[0].args_json()["amount"], "50");
    claim.succeed(0);
    t.settle();
    assert_eq!(claim.result::<U128>(), Some(U128(50)));
    assert_eq!(t.contract().claimable(alice(), token_b()), U128(0));
}

#[test]
fn a_take_that_doesnt_match_is_refunded() {
    let mut t = setup();
    for (token, amount, id) in [(token_b(), 49, 0), (token_a(), 50, 0), (token_b(), 50, 7)] {
        let run = take(&mut t, token, amount, id);
        assert_eq!(run.result::<U128>(), Some(U128(amount)), "{amount} of {id}");
        assert!(run.pending_calls().is_empty());
    }
    let run = send(&mut t, token_b(), bob(), 5, "not json");
    assert_eq!(run.result::<U128>(), Some(U128(5)));
    assert_eq!(t.contract().get_offer(0), Some(offer()), "untouched");
}

#[test]
fn an_offer_being_taken_cant_be_taken_or_cancelled_again() {
    let mut t = setup();
    let first = take(&mut t, token_b(), 50, 0);
    // A second taker, while the first take's transfers run.
    as_caller(&token_b(), 0);
    let msg = take_msg(0);
    let (_, second) =
        t.interleave(|c| c.ft_on_transfer(acc("carol.near"), U128(50), msg.as_str().try_into().unwrap()));
    assert_eq!(second.unwrap().result::<U128>(), Some(U128(50)), "refunded: the offer is off the book");
    as_caller(&alice(), 1);
    let (_, cancel) = t.interleave(|c| c.cancel(0));
    assert_eq!(cancel.unwrap().error().as_deref(), Some("NoSuchOffer"));

    first.succeed(0);
    first.step();
    first.succeed(0);
    t.settle();
    assert_eq!(first.result::<U128>(), Some(U128(0)));
}

#[test]
fn the_maker_cancels() {
    let mut t = setup();
    as_caller(&bob(), 1);
    assert_eq!(t.start(|c| c.cancel(0)).error().as_deref(), Some("NotTheMaker"));

    as_caller(&alice(), 1);
    let run = t.start(|c| c.cancel(0));
    assert_ft_transfer(&run.pending_calls()[0], token_a(), "alice.near", "100");
    run.revert(0);
    t.settle();
    assert_eq!(run.error().as_deref(), Some("TransferFailed"));
    assert_eq!(t.contract().get_offer(0), Some(offer()), "back on the book");

    let run = t.start(|c| c.cancel(0));
    run.succeed(0);
    t.settle();
    assert_eq!(run.result::<()>(), Some(()));
    assert_eq!(t.contract().get_offer(0), None);
}
