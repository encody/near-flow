//! `#[near_flow::ext]` interfaces for NEAR's token and storage NEPs, so a flow can
//! `.await` a standard contract without declaring the interface itself:
//!
//! | Module | Standard | Interfaces |
//! |---|---|---|
//! | [`storage`] | NEP-145 storage management | [`storage::ext_storage_management`] |
//! | [`ft`] | NEP-141 fungible token, NEP-148 metadata | [`ft::ext_ft_core`], [`ft::ext_ft_metadata`], [`ft::ext_ft_receiver`] |
//! | [`nft`] | NEP-171 non-fungible token, with NEP-177 metadata, NEP-178 approvals, NEP-181 enumeration, NEP-199 payouts | [`nft::ext_nft_core`], [`nft::ext_nft_metadata`], [`nft::ext_nft_approval`], [`nft::ext_nft_enumeration`], [`nft::ext_nft_payout`], [`nft::ext_nft_receiver`] |
//! | [`mt`] | NEP-245 multi token | [`mt::ext_mt_core`], [`mt::ext_mt_receiver`] |
//!
//! NEPs are frozen, so every NEP interface shares this crate and one version.
//! An interface that follows a deployed contract's source instead, whose API
//! changes on that contract's schedule, gets its own crate: the MPC signer's
//! is `near-flow-ext-mpc-signer`.
//!
//! ```
//! # use near_flow::prelude::*;
//! # use near_sdk::{json_types::U128, near, AccountId, PanicOnDefault};
//! # #[near(contract_state)]
//! # #[derive(PanicOnDefault)]
//! # pub struct C {}
//! # #[near_flow::flow(unprofiled)]
//! # #[near]
//! # impl C {
//! # pub async fn pay(&mut self, token: AccountId, receiver_id: AccountId, amount: U128) {
//! use near_flow_ext_nep::ft::ext_ft_core;
//!
//! let Ok(Ok(())) = ext_ft_core::ext_awaitable(token)
//!     .ft_transfer(receiver_id, amount, None)
//!     .deposit(ONE_YOCTO)
//!     .await
//! else {
//!     /* compensate */
//!     return;
//! };
//! # }
//! # }
//! # fn main() {}
//! ```
//!
//! **Bounds.** A flow's gas budget charges a call's arguments and result at
//! their types' bounds (`MaxJsonLen`), so every type here is bounded where the
//! standard leaves a string or a list open: a memo, a `msg`, a token id, a
//! metadata field, a page of tokens. The bounds are in [`limits`]. Each
//! bounded type encodes exactly as the standard's JSON does, so these
//! interfaces call any contract that implements the standard. A value past a
//! bound can't be sent, and a result past one decodes as
//! [`Unreadable`](near_flow::Unreadable). Results are also cut at the
//! calling contract's result cap (`#[flow(max_result_len = ..)]`), so a long
//! enumeration page is best asked for with a small `limit`.
//!
//! Each type also has a `MaxBorshSize`, so a flow can carry it across an
//! `.await`.
//!
//! A method that the standard marks payable says what deposit it needs; set
//! it on the call with `.deposit(..)`.

#![warn(missing_docs)]

pub mod ft;
pub mod mt;
pub mod nft;
pub mod storage;

/// The bounds this crate puts on what the standards leave open.
pub mod limits {
    /// A transfer's `memo`, in bytes.
    pub const MEMO_LEN: usize = 256;
    /// A `*_transfer_call`'s `msg`, in bytes.
    pub const MSG_LEN: usize = 4096;
    /// An NFT or multi-token id, in bytes.
    pub const TOKEN_ID_LEN: usize = 256;
    /// A short metadata string (a name, a symbol, a spec version, a
    /// timestamp), in bytes.
    pub const SHORT_LEN: usize = 256;
    /// A metadata URL (`reference`, `media`, `base_uri`), in bytes.
    pub const URL_LEN: usize = 512;
    /// A metadata hash, Base64 (a SHA-256 hash is 44 bytes), in bytes.
    pub const HASH_LEN: usize = 64;
    /// A token's icon, usually a data URL, in bytes.
    pub const ICON_LEN: usize = 8192;
    /// An NFT's `description` or `extra`, in bytes.
    pub const TEXT_LEN: usize = 2048;
    /// Accounts approved for one NFT, and accounts in one payout.
    pub const MAX_ACCOUNTS: usize = 32;
    /// Tokens in one enumeration page or one multi-token batch.
    pub const MAX_TOKENS: usize = 32;
}

use near_flow::BoundedString;

/// A transfer's memo.
pub type Memo = BoundedString<{ limits::MEMO_LEN }>;
/// A `*_transfer_call`'s message to the receiver.
pub type Msg = BoundedString<{ limits::MSG_LEN }>;
/// An NFT or multi-token id.
pub type TokenId = BoundedString<{ limits::TOKEN_ID_LEN }>;
