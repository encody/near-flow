//! Example: atomic swaps between two NEP-141 tokens.
//!
//! A maker offers `give_amount` of one token for `want_amount` of another,
//! by sending the first to this contract with `ft_transfer_call` and a
//! `msg` of `{"make":{"want_token":..,"want_amount":..}}`. A taker fills
//! the offer by sending exactly what it wants, with
//! `{"take":{"offer_id":..}}`. The take is a flow, in `ft_on_transfer`:
//!
//! 1. it pays the taker what the maker offered; if that reverts (the taker
//!    isn't registered with the token, say), the offer goes back on the
//!    book and the flow returns the taker's payment as unused, so the
//!    taker's token refunds it, as NEP-141 does for any receiver;
//! 2. it pays the maker; if that reverts, the payment is kept for the maker
//!    to `claim`, since the taker has already been paid.
//!
//! With plain near-sdk, that is an `ft_on_transfer` returning a promise
//! chain, two `#[private]` callbacks each handed the offer back as
//! arguments, and the unused amount threaded through `PromiseOrValue`. Here
//! the compensation for each step is the `else` branch under it.
//!
//! An offer being taken or cancelled is off the book while its transfers
//! run, so no other take or cancel can reach it: no lock is needed.
//!
//! **Gas.** A take needs about 22 Tgas, on top of what the taker's token
//! keeps for its own `ft_transfer_call` (about 15 for the example token,
//! which passes the rest on): a taker attaches about 40. Most of it is the
//! protocol's fee for each receipt of the two transfers and their resumes.
//! A make needs the same: `ft_on_transfer`'s entry checks the budget of its
//! most expensive path, the take, before reading `msg`; what a make doesn't
//! use is refunded. With less, `ft_on_transfer` fails at its entry, before
//! anything happens, and the token refunds the sender.
//!
//! This is an example: it doesn't charge makers for the storage their
//! offers use, which a deployed contract would (NEP-145).

use near_flow::prelude::*;
use near_flow_ext_standards::ft::{ext_ft_core as ext_ft, Msg};
use near_sdk::json_types::U128;
use near_sdk::store::LookupMap;
use near_sdk::{assert_one_yocto, env, near, serde_json, AccountId, PanicOnDefault};

#[near(serializers = [json, borsh])]
#[derive(MaxBorshSize, Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub maker: AccountId,
    pub give_token: AccountId,
    pub give_amount: U128,
    pub want_token: AccountId,
    pub want_amount: U128,
}

/// What a `msg` sent with tokens asks for.
#[near(serializers = [json])]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Make { want_token: AccountId, want_amount: U128 },
    Take { offer_id: u64 },
}

#[near(serializers = [json])]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwapError {
    NoSuchOffer,
    NotTheMaker,
    NothingToClaim,
    TransferFailed,
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct Swap {
    offers: LookupMap<u64, Offer>,
    next_offer: u64,
    /// (account, token) → payments that couldn't be delivered.
    claimable: LookupMap<(AccountId, AccountId), u128>,
}

#[near_flow::flow]
#[near]
impl Swap {
    #[init]
    pub fn new() -> Self {
        Self { offers: LookupMap::new(b"o"), next_offer: 0, claimable: LookupMap::new(b"c") }
    }

    /// NEP-141 receiver: makes an offer, or takes one. Resolves to the
    /// amount unused, which the token refunds to the sender: all of it when
    /// the `msg` doesn't parse or the take can't go through.
    pub async fn ft_on_transfer(&mut self, sender_id: AccountId, amount: U128, msg: Msg) -> U128 {
        let token = env::predecessor_account_id();
        let Ok(action) = serde_json::from_str::<Action>(&msg) else {
            return amount;
        };
        let offer_id = match action {
            Action::Make { want_token, want_amount } => {
                let offer = Offer {
                    maker: sender_id,
                    give_token: token,
                    give_amount: amount,
                    want_token,
                    want_amount,
                };
                let id = self.next_offer;
                self.next_offer += 1;
                env::log_str(&format!("offer {id}: {offer:?}"));
                self.offers.insert(id, offer);
                return U128(0);
            }
            Action::Take { offer_id } => offer_id,
        };
        // Off the book while it's taken: a second take or a cancel finds
        // nothing.
        let Some(offer) = self.offers.remove(&offer_id) else {
            return amount;
        };
        if token != offer.want_token || amount != offer.want_amount {
            self.offers.insert(offer_id, offer);
            return amount;
        }

        let Ok(_) = ext_ft::ext_awaitable(offer.give_token.clone())
            .ft_transfer(sender_id.clone(), offer.give_amount, None)
            .deposit(ONE_YOCTO)
            .await
        else {
            // The taker couldn't be paid: the offer stands, and the taker's
            // payment goes back.
            self.offers.insert(offer_id, offer);
            return amount;
        };

        let paid = ext_ft::ext_awaitable(token.clone())
            .ft_transfer(offer.maker.clone(), amount, None)
            .deposit(ONE_YOCTO)
            .await;
        if paid.is_err() {
            // The taker has been paid, so the payment is the maker's: kept
            // here for them to claim.
            self.credit(&offer.maker, &token, amount.0);
        }
        U128(0)
    }

    /// Takes an offer off the book and returns the maker's tokens.
    #[payable]
    pub async fn cancel(&mut self, offer_id: u64) -> Result<(), SwapError> {
        assert_one_yocto();
        // Off the book while its tokens go back, as for a take.
        let Some(offer) = self.offers.remove(&offer_id) else {
            return Err(SwapError::NoSuchOffer);
        };
        if offer.maker != env::predecessor_account_id() {
            self.offers.insert(offer_id, offer);
            return Err(SwapError::NotTheMaker);
        }
        let Ok(_) = ext_ft::ext_awaitable(offer.give_token.clone())
            .ft_transfer(offer.maker.clone(), offer.give_amount, None)
            .deposit(ONE_YOCTO)
            .await
        else {
            self.offers.insert(offer_id, offer);
            return Err(SwapError::TransferFailed);
        };
        Ok(())
    }

    /// Sends the caller what is kept for them in `token`.
    pub async fn claim(&mut self, token: AccountId) -> Result<U128, SwapError> {
        let account = env::predecessor_account_id();
        let Some(amount) = self.claimable.remove(&(account.clone(), token.clone())) else {
            return Err(SwapError::NothingToClaim);
        };
        let Ok(_) = ext_ft::ext_awaitable(token.clone())
            .ft_transfer(account.clone(), U128(amount), None)
            .deposit(ONE_YOCTO)
            .await
        else {
            self.credit(&account, &token, amount);
            return Err(SwapError::TransferFailed);
        };
        Ok(U128(amount))
    }

    pub fn get_offer(&self, offer_id: u64) -> Option<Offer> {
        self.offers.get(&offer_id).cloned()
    }

    pub fn claimable(&self, account_id: AccountId, token: AccountId) -> U128 {
        U128(self.claimable.get(&(account_id, token)).copied().unwrap_or(0))
    }
}

impl Swap {
    fn credit(&mut self, account: &AccountId, token: &AccountId, amount: u128) {
        *self.claimable.entry((account.clone(), token.clone())).or_insert(0) += amount;
    }
}
