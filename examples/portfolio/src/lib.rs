//! Example: an account's balances across many NEP-141 tokens, read in one
//! call.
//!
//! `holdings(account_id, tokens)` asks each token for `ft_balance_of`, all
//! at once, and returns one entry per token in the order given. A token
//! that doesn't answer with a balance (it doesn't exist, or isn't
//! NEP-141) gets `None`; the others are still reported.
//!
//! With plain near-sdk, that is a promise per token joined with `.and(..)`,
//! a `#[private]` callback handed the token list again as an argument, and
//! a loop over `env::promise_result(i)` that decodes each result by hand.
//! Here it is one `join_all(..).await`: the token list is still in
//! scope after it, and each result is already decoded: whether the call
//! ran, and whether its answer was a balance.
//!
//! **The bound.** `tokens` holds at most [`MAX_TOKENS`], so the reads fit
//! in one step, and the budget covers that many whatever the list's length.
//! A longer list doesn't deserialize: the call fails before anything is
//! read.
//!
//! **Gas.** The budget covers sixteen reads whatever the list's length,
//! since it is checked before the list is read: about 52 Tgas, so attach 60.
//! With less, the call fails at its entry, before anything is read. What a
//! shorter list doesn't use is refunded.

use near_flow::prelude::*;
use near_flow_ext_nep::ft::ext_ft_core as ext_ft;
use near_sdk::json_types::U128;
use near_sdk::{near, AccountId, PanicOnDefault};

/// The most tokens one call reads.
pub const MAX_TOKENS: usize = 16;

/// One token's answer.
#[near(serializers = [json])]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holding {
    pub token: AccountId,
    /// `None` if the token didn't answer.
    pub balance: Option<U128>,
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct Portfolio {}

#[near_flow::flow]
#[near]
impl Portfolio {
    #[init]
    pub fn new() -> Self {
        Self {}
    }

    /// `account_id`'s balance in each of `tokens`, read in parallel.
    pub async fn holdings(
        &mut self,
        account_id: AccountId,
        tokens: BoundedVec<AccountId, MAX_TOKENS>,
    ) -> BoundedVec<Holding, MAX_TOKENS> {
        let balances = join_all::<MAX_TOKENS, _>(
            tokens.clone().map(|token| ext_ft::ext_awaitable(token).ft_balance_of(account_id.clone())),
        )
        .await;
        let mut balances = balances.into_iter();
        tokens.map(|token| {
            let balance = balances.next().expect("one result per token");
            // Reverted, or answered with something that isn't a balance.
            Holding { token, balance: balance.ok().and_then(Result::ok) }
        })
    }
}
