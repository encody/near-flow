//! NEP-245, multi token: many fungible and non-fungible tokens in one
//! contract.
//! <https://github.com/near/NEPs/blob/master/neps/nep-0245.md>

use near_flow::{BoundedVec, MaxBorshSize, MaxJsonLen};
use near_sdk::json_types::U128;
use near_sdk::{near, AccountId, PromiseOrValue};

use crate::limits::MAX_TOKENS;
pub use crate::{Memo, Msg, TokenId};

/// A token, as `mt_token` returns it.
#[near(serializers = [json, borsh])]
#[derive(Clone, Debug, PartialEq, Eq, MaxJsonLen, MaxBorshSize)]
pub struct Token {
    pub token_id: TokenId,
    /// For a non-fungible token.
    pub owner_id: Option<AccountId>,
}

/// An approval to transfer someone else's tokens: the owner, and the
/// approval's id.
pub type Approval = (AccountId, u64);

/// One entry per token in a batch, in order: at most
/// [`MAX_TOKENS`](crate::limits::MAX_TOKENS) here.
pub type Batch<T> = BoundedVec<T, MAX_TOKENS>;

#[near_flow::ext(ext_mt_core)]
pub trait MultiTokenCore {
    /// Needs 1 yoctoNEAR. `approval` when the caller transfers someone
    /// else's tokens.
    fn mt_transfer(
        &mut self,
        receiver_id: AccountId,
        token_id: TokenId,
        amount: U128,
        approval: Option<Approval>,
        memo: Option<Memo>,
    );

    /// Needs 1 yoctoNEAR. `token_ids` and `amounts` pair up, as do
    /// `approvals`.
    fn mt_batch_transfer(
        &mut self,
        receiver_id: AccountId,
        token_ids: Batch<TokenId>,
        amounts: Batch<U128>,
        approvals: Option<Batch<Option<Approval>>>,
        memo: Option<Memo>,
    );

    /// Needs 1 yoctoNEAR. Transfers the tokens, calls the receiver's
    /// `mt_on_transfer` with `msg`, and refunds what it returns as unused.
    /// Resolves to the amounts the receiver kept.
    fn mt_transfer_call(
        &mut self,
        receiver_id: AccountId,
        token_id: TokenId,
        amount: U128,
        approval: Option<Approval>,
        memo: Option<Memo>,
        msg: Msg,
    ) -> PromiseOrValue<Batch<U128>>;

    /// Needs 1 yoctoNEAR. [`mt_transfer_call`](MultiTokenCore::mt_transfer_call)
    /// for a batch.
    #[allow(clippy::too_many_arguments)]
    fn mt_batch_transfer_call(
        &mut self,
        receiver_id: AccountId,
        token_ids: Batch<TokenId>,
        amounts: Batch<U128>,
        approvals: Option<Batch<Option<Approval>>>,
        memo: Option<Memo>,
        msg: Msg,
    ) -> PromiseOrValue<Batch<U128>>;

    /// `None` for each id that isn't a token.
    fn mt_token(&self, token_ids: Batch<TokenId>) -> Batch<Option<Token>>;

    fn mt_balance_of(&self, account_id: AccountId, token_id: TokenId) -> U128;

    fn mt_batch_balance_of(&self, account_id: AccountId, token_ids: Batch<TokenId>) -> Batch<U128>;

    /// `None` if `token_id` isn't a token.
    fn mt_supply(&self, token_id: TokenId) -> Option<U128>;

    fn mt_batch_supply(&self, token_ids: Batch<TokenId>) -> Batch<Option<U128>>;
}

/// What a contract implements to receive `mt_transfer_call` and
/// `mt_batch_transfer_call`.
#[near_flow::ext(ext_mt_receiver)]
pub trait MultiTokenReceiver {
    /// Resolves to the unused amount of each token, which the contract
    /// refunds.
    ///
    /// **Gas.** The contract calls whichever receiver its caller names, so
    /// profiling would measure only the tests' receiver: the call reserves
    /// exactly 0 and lives on its share of the gas its caller attached.
    #[exact_gas(::near_sdk::Gas::from_gas(0))]
    fn mt_on_transfer(
        &mut self,
        sender_id: AccountId,
        previous_owner_ids: Batch<AccountId>,
        token_ids: Batch<TokenId>,
        amounts: Batch<U128>,
        msg: Msg,
    ) -> PromiseOrValue<Batch<U128>>;
}
