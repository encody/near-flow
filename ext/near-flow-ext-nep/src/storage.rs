//! NEP-145, storage management: an account pays for the storage it uses on
//! a contract before using it.
//! <https://github.com/near/NEPs/blob/master/neps/nep-0145.md>

use near_flow::{MaxBorshSize, MaxJsonLen};
use near_sdk::json_types::U128;
use near_sdk::{AccountId, near};

/// An account's storage balance on a contract, in yoctoNEAR.
#[near(serializers = [json, borsh])]
#[derive(Clone, Debug, PartialEq, Eq, MaxJsonLen, MaxBorshSize)]
pub struct StorageBalance {
    /// The whole balance.
    pub total: U128,
    /// What the account may withdraw.
    pub available: U128,
}

/// The least and the most a contract accepts as an account's storage
/// balance, in yoctoNEAR.
#[near(serializers = [json, borsh])]
#[derive(Clone, Debug, PartialEq, Eq, MaxJsonLen, MaxBorshSize)]
pub struct StorageBalanceBounds {
    /// The least balance, which registers the account.
    pub min: U128,
    /// The most balance, if there is a limit.
    pub max: Option<U128>,
}

/// Storage management (NEP-145).
#[near_flow::ext(ext_storage_management)]
pub trait StorageManagement {
    /// Payable: the deposit is added to `account_id`'s balance (the
    /// caller's if `None`). With `registration_only`, only the minimum is
    /// kept and the rest refunded.
    fn storage_deposit(
        &mut self,
        account_id: Option<AccountId>,
        registration_only: Option<bool>,
    ) -> StorageBalance;

    /// Needs 1 yoctoNEAR. Withdraws `amount` of the available balance (all
    /// of it if `None`).
    fn storage_withdraw(&mut self, amount: Option<U128>) -> StorageBalance;

    /// Needs 1 yoctoNEAR. Unregisters the caller and refunds its balance;
    /// `force` gives up anything it still holds. `false` if it wasn't
    /// registered.
    fn storage_unregister(&mut self, force: Option<bool>) -> bool;

    /// The least and the most balance the contract accepts.
    fn storage_balance_bounds(&self) -> StorageBalanceBounds;

    /// `account_id`'s storage balance: `None` if it isn't registered.
    fn storage_balance_of(&self, account_id: AccountId) -> Option<StorageBalance>;
}
