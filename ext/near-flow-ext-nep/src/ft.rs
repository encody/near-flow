//! NEP-141, fungible token, and NEP-148, its metadata.
//! <https://github.com/near/NEPs/blob/master/neps/nep-0141.md>,
//! <https://github.com/near/NEPs/blob/master/neps/nep-0148.md>

use near_flow::{BoundedString, MaxBorshSize, MaxJsonLen};
use near_sdk::json_types::U128;
use near_sdk::{near, AccountId, PromiseOrValue};

use crate::limits::{HASH_LEN, ICON_LEN, SHORT_LEN, URL_LEN};
pub use crate::{Memo, Msg};

/// A fungible token (NEP-141).
#[near_flow::ext(ext_ft_core)]
pub trait FungibleTokenCore {
    /// Needs 1 yoctoNEAR. The receiver must be registered (NEP-145).
    fn ft_transfer(&mut self, receiver_id: AccountId, amount: U128, memo: Option<Memo>);

    /// Needs 1 yoctoNEAR. Transfers `amount`, calls the receiver's
    /// `ft_on_transfer` with `msg`, and refunds what it returns as unused.
    /// Resolves to the amount the receiver kept.
    ///
    /// **Gas.** Tokens built on near-contract-standards 4.x or older (wNEAR among them)
    /// refuse this call with 30 Tgas or less, and keep 30 Tgas for themselves
    /// whatever the receiver uses. Calling one, reserve for it at the call
    /// site (`.reserve_gas(..)`), or profile against its own code. Newer
    /// tokens share their unused gas with the receiver instead, so the
    /// interface declares no floor.
    fn ft_transfer_call(
        &mut self,
        receiver_id: AccountId,
        amount: U128,
        memo: Option<Memo>,
        msg: Msg,
    ) -> PromiseOrValue<U128>;

    /// The total supply.
    fn ft_total_supply(&self) -> U128;

    /// `account_id`'s balance.
    fn ft_balance_of(&self, account_id: AccountId) -> U128;
}

/// The token's metadata (NEP-148).
#[near(serializers = [json, borsh])]
#[derive(Clone, Debug, PartialEq, Eq, MaxJsonLen, MaxBorshSize)]
pub struct FungibleTokenMetadata {
    /// `"ft-1.0.0"`.
    pub spec: BoundedString<SHORT_LEN>,
    /// The token's name.
    pub name: BoundedString<SHORT_LEN>,
    /// The token's ticker symbol.
    pub symbol: BoundedString<SHORT_LEN>,
    /// Usually a data URL.
    pub icon: Option<BoundedString<ICON_LEN>>,
    /// A URL to more information, off chain.
    pub reference: Option<BoundedString<URL_LEN>>,
    /// Base64 SHA-256 of what `reference` points to.
    pub reference_hash: Option<BoundedString<HASH_LEN>>,
    /// How many decimal places an amount has: `1` is 10^-`decimals` of a token.
    pub decimals: u8,
}

/// A fungible token's metadata (NEP-148).
#[near_flow::ext(ext_ft_metadata)]
pub trait FungibleTokenMetadataProvider {
    /// The token's metadata.
    fn ft_metadata(&self) -> FungibleTokenMetadata;
}

/// What a contract implements to receive `ft_transfer_call`: the token
/// calls it, and refunds the amount it returns.
#[near_flow::ext(ext_ft_receiver)]
pub trait FungibleTokenReceiver {
    /// Resolves to the unused amount, which the token refunds to
    /// `sender_id`.
    ///
    /// **Gas.** The token calls whichever receiver its caller names, so
    /// profiling would measure only the tests' receiver: the call reserves
    /// exactly 0 and lives on its share of the gas its caller attached.
    #[exact_gas(::near_sdk::Gas::from_gas(0))]
    fn ft_on_transfer(&mut self, sender_id: AccountId, amount: U128, msg: Msg) -> PromiseOrValue<U128>;
}
