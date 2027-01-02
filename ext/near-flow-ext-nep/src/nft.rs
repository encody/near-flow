//! NEP-171, non-fungible token, with its extensions: NEP-177 metadata,
//! NEP-178 approval management, NEP-181 enumeration and NEP-199 payouts.
//! <https://github.com/near/NEPs/blob/master/neps/nep-0171.md>

use near_flow::{BoundedBTreeMap, BoundedString, BoundedVec, MaxBorshSize, MaxJsonLen};
use near_sdk::json_types::U128;
use near_sdk::{AccountId, PromiseOrValue, near};

use crate::limits::{HASH_LEN, ICON_LEN, MAX_ACCOUNTS, MAX_TOKENS, SHORT_LEN, TEXT_LEN, URL_LEN};
pub use crate::{Memo, Msg, TokenId};

/// A token, as `nft_token` and enumeration return it.
#[near(serializers = [json, borsh])]
#[derive(Clone, Debug, PartialEq, Eq, MaxJsonLen, MaxBorshSize)]
pub struct Token {
    /// The token's id.
    pub token_id: TokenId,
    /// The account that owns it.
    pub owner_id: AccountId,
    /// With NEP-177.
    pub metadata: Option<TokenMetadata>,
    /// With NEP-178: each approved account and its approval id.
    pub approved_account_ids: Option<BoundedBTreeMap<AccountId, u64, MAX_ACCOUNTS>>,
}

/// One token's metadata (NEP-177).
#[near(serializers = [json, borsh])]
#[derive(Clone, Debug, Default, PartialEq, Eq, MaxJsonLen, MaxBorshSize)]
pub struct TokenMetadata {
    /// The token's title.
    pub title: Option<BoundedString<SHORT_LEN>>,
    /// A free-form description.
    pub description: Option<BoundedString<TEXT_LEN>>,
    /// A URL to the token's media, preferably decentralized storage.
    pub media: Option<BoundedString<URL_LEN>>,
    /// Base64 SHA-256 of what `media` points to.
    pub media_hash: Option<BoundedString<HASH_LEN>>,
    /// How many copies of this metadata exist, when the token was minted.
    pub copies: Option<u64>,
    /// When the token was issued, as Unix epoch milliseconds.
    pub issued_at: Option<BoundedString<SHORT_LEN>>,
    /// When the token expires, as Unix epoch milliseconds.
    pub expires_at: Option<BoundedString<SHORT_LEN>>,
    /// When the token starts being valid, as Unix epoch milliseconds.
    pub starts_at: Option<BoundedString<SHORT_LEN>>,
    /// When the metadata was last updated, as Unix epoch milliseconds.
    pub updated_at: Option<BoundedString<SHORT_LEN>>,
    /// Anything else the contract stores, usually JSON.
    pub extra: Option<BoundedString<TEXT_LEN>>,
    /// A URL to more information, off chain.
    pub reference: Option<BoundedString<URL_LEN>>,
    /// Base64 SHA-256 of what `reference` points to.
    pub reference_hash: Option<BoundedString<HASH_LEN>>,
}

/// The contract's metadata (NEP-177).
#[near(serializers = [json, borsh])]
#[derive(Clone, Debug, PartialEq, Eq, MaxJsonLen, MaxBorshSize)]
pub struct NFTContractMetadata {
    /// `"nft-1.0.0"`.
    pub spec: BoundedString<SHORT_LEN>,
    /// The collection's name.
    pub name: BoundedString<SHORT_LEN>,
    /// The collection's ticker symbol.
    pub symbol: BoundedString<SHORT_LEN>,
    /// Usually a data URL.
    pub icon: Option<BoundedString<ICON_LEN>>,
    /// The URL that relative `media` and `reference` URLs are resolved
    /// against.
    pub base_uri: Option<BoundedString<URL_LEN>>,
    /// A URL to more information, off chain.
    pub reference: Option<BoundedString<URL_LEN>>,
    /// Base64 SHA-256 of what `reference` points to.
    pub reference_hash: Option<BoundedString<HASH_LEN>>,
}

/// What a sale pays each account, in yoctoNEAR (NEP-199).
#[near(serializers = [json, borsh])]
#[derive(Clone, Debug, PartialEq, Eq, MaxJsonLen, MaxBorshSize)]
pub struct Payout {
    /// Each account's share.
    pub payout: BoundedBTreeMap<AccountId, U128, MAX_ACCOUNTS>,
}

/// A page of tokens.
pub type Tokens = BoundedVec<Token, MAX_TOKENS>;

/// A non-fungible token contract (NEP-171).
#[near_flow::ext(ext_nft_core)]
pub trait NonFungibleTokenCore {
    /// Needs 1 yoctoNEAR. `approval_id` when the caller is an approved
    /// account (NEP-178).
    fn nft_transfer(
        &mut self,
        receiver_id: AccountId,
        token_id: TokenId,
        approval_id: Option<u64>,
        memo: Option<Memo>,
    );

    /// Needs 1 yoctoNEAR. Transfers the token, calls the receiver's
    /// `nft_on_transfer` with `msg`, and returns the token if it asks.
    /// Resolves to whether the receiver kept it.
    ///
    /// **Gas.** Tokens built on near-contract-standards 4.x or older (many deployed NFT contracts)
    /// refuse this call with 30 Tgas or less, and keep 30 Tgas for themselves
    /// whatever the receiver uses. Calling one, reserve for it at the call
    /// site (`.reserve_gas(..)`), or profile against its own code. Newer
    /// tokens share their unused gas with the receiver instead, so the
    /// interface declares no floor.
    fn nft_transfer_call(
        &mut self,
        receiver_id: AccountId,
        token_id: TokenId,
        approval_id: Option<u64>,
        memo: Option<Memo>,
        msg: Msg,
    ) -> PromiseOrValue<bool>;

    /// The token `token_id`, or `None` if there is none.
    fn nft_token(&self, token_id: TokenId) -> Option<Token>;
}

/// A non-fungible token contract's metadata (NEP-177).
#[near_flow::ext(ext_nft_metadata)]
pub trait NonFungibleTokenMetadataProvider {
    /// The contract's metadata.
    fn nft_metadata(&self) -> NFTContractMetadata;
}

/// Approval management (NEP-178): letting other accounts transfer a token.
#[near_flow::ext(ext_nft_approval)]
pub trait NonFungibleTokenApproval {
    /// Payable, for the approval's storage. Approves `account_id` to
    /// transfer the token; with `msg`, calls its `nft_on_approve`.
    fn nft_approve(&mut self, token_id: TokenId, account_id: AccountId, msg: Option<Msg>);

    /// Needs 1 yoctoNEAR. Revokes `account_id`'s approval for the token.
    fn nft_revoke(&mut self, token_id: TokenId, account_id: AccountId);

    /// Needs 1 yoctoNEAR. Revokes every approval for the token.
    fn nft_revoke_all(&mut self, token_id: TokenId);

    /// Whether `approved_account_id` may transfer the token, with
    /// `approval_id` if given.
    fn nft_is_approved(
        &self,
        token_id: TokenId,
        approved_account_id: AccountId,
        approval_id: Option<u64>,
    ) -> bool;
}

/// Enumeration (NEP-181): listing a contract's tokens. Pages are at most
/// [`MAX_TOKENS`] long here:
/// ask with a `limit` no larger, and smaller where tokens carry much
/// metadata, to stay under the calling contract's result cap.
#[near_flow::ext(ext_nft_enumeration)]
pub trait NonFungibleTokenEnumeration {
    /// How many tokens exist.
    fn nft_total_supply(&self) -> U128;

    /// A page of all tokens, from `from_index`.
    fn nft_tokens(&self, from_index: Option<U128>, limit: Option<u64>) -> Tokens;

    /// How many tokens `account_id` owns.
    fn nft_supply_for_owner(&self, account_id: AccountId) -> U128;

    /// A page of `account_id`'s tokens, from `from_index`.
    fn nft_tokens_for_owner(
        &self,
        account_id: AccountId,
        from_index: Option<U128>,
        limit: Option<u64>,
    ) -> Tokens;
}

/// Royalties and payouts (NEP-199).
#[near_flow::ext(ext_nft_payout)]
pub trait NonFungibleTokenPayout {
    /// How a sale for `balance` would be split, in at most
    /// `max_len_payout` entries.
    fn nft_payout(&self, token_id: TokenId, balance: U128, max_len_payout: Option<u32>) -> Payout;

    /// Needs 1 yoctoNEAR. Transfers the token, as `nft_transfer`, and
    /// returns how a sale for `balance` is split.
    #[allow(clippy::too_many_arguments)]
    fn nft_transfer_payout(
        &mut self,
        receiver_id: AccountId,
        token_id: TokenId,
        approval_id: Option<u64>,
        memo: Option<Memo>,
        balance: U128,
        max_len_payout: Option<u32>,
    ) -> Payout;
}

/// What a contract implements to receive `nft_transfer_call`.
#[near_flow::ext(ext_nft_receiver)]
pub trait NonFungibleTokenReceiver {
    /// Resolves to `true` to return the token to `previous_owner_id`.
    ///
    /// **Gas.** The token calls whichever receiver its caller names, so
    /// profiling would measure only the tests' receiver: the call reserves
    /// exactly 0 and lives on its share of the gas its caller attached.
    #[exact_gas(::near_sdk::Gas::from_gas(0))]
    fn nft_on_transfer(
        &mut self,
        sender_id: AccountId,
        previous_owner_id: AccountId,
        token_id: TokenId,
        msg: Msg,
    ) -> PromiseOrValue<bool>;
}

/// What a contract implements to be told of an approval with a `msg`
/// (NEP-178).
#[near_flow::ext(ext_nft_approval_receiver)]
pub trait NonFungibleTokenApprovalReceiver {
    /// The token approved this contract for `token_id`, with `approval_id`,
    /// and passes on the approver's `msg`.
    ///
    /// **Gas.** The token calls whichever account its caller approves, so
    /// profiling would measure only the tests' receiver: the call reserves
    /// exactly 0 and lives on its share of the gas its caller attached.
    #[exact_gas(::near_sdk::Gas::from_gas(0))]
    fn nft_on_approve(&mut self, token_id: TokenId, owner_id: AccountId, approval_id: u64, msg: Msg);
}
