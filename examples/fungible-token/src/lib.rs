//! Example: a NEP-141 fungible token (with NEP-145 storage management,
//! NEP-148 metadata and NEP-300 events) whose `ft_transfer_call` is a flow.
//!
//! With plain near-sdk, `ft_transfer_call` is three methods: the entry
//! transfers and calls the receiver's `ft_on_transfer`, then a `#[private]`
//! `ft_resolve_transfer` callback, attached with `.then(..)` and handed the
//! sender, receiver and amount again as arguments, reads the receiver's
//! answer from `env::promise_result` and refunds what it didn't use. Here
//! it is one function: the refund is the code after the `.await`, with the
//! locals it needs still in scope. There is no `ft_resolve_transfer`;
//! nothing outside the contract calls it, so the standard's interface is
//! unchanged.
//!
//! `msg` and `memo` are bounded (`Msg`, 4 KiB, and `Memo`, 256 bytes, from
//! `near-flow-ext-standards`), so a flow's gas budget charges them at those
//! bounds instead of at the 64 KiB default cap for an unbounded `String`.
//! A longer `msg` is refused when the arguments are read.
//!
//! **Gas.** The flow needs about 15 Tgas of prepaid gas (19 with a `msg` at
//! its bound). `ft_on_transfer` reserves nothing (its interface's
//! `#[exact_gas]` of 0): the receiver gets whatever the caller attached
//! beyond that, as with any NEP-141 token, so what a transfer needs depends
//! on its receiver, not on the receivers this token was tested with. A
//! receiver that runs out of gas reverts, and the sender is refunded.

use near_flow::prelude::*;
use near_flow_ext_standards::ft::{ext_ft_receiver, FungibleTokenMetadata, Memo, Msg};
use near_flow_ext_standards::storage::{StorageBalance, StorageBalanceBounds};
use near_sdk::json_types::U128;
use near_sdk::serde_json::json;
use near_sdk::store::LookupMap;
use near_sdk::{assert_one_yocto, env, near, require, AccountId, NearToken, PanicOnDefault, Promise};

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct Token {
    /// Registered accounts and their balances (NEP-145: an account must be
    /// registered to hold tokens).
    accounts: LookupMap<AccountId, u128>,
    total_supply: u128,
    /// The storage one account takes, paid for by `storage_deposit`.
    account_storage: u64,
    metadata: FungibleTokenMetadata,
}

#[near_flow::flow]
#[near]
impl Token {
    /// Mints `total_supply` to `owner_id`.
    #[init]
    pub fn new(owner_id: AccountId, total_supply: U128, metadata: FungibleTokenMetadata) -> Self {
        let mut token =
            Self { accounts: LookupMap::new(b"a"), total_supply: 0, account_storage: 0, metadata };
        token.account_storage = token.measure_account_storage();
        token.accounts.insert(owner_id.clone(), 0);
        token.mint(&owner_id, total_supply.0, Some("new"));
        token
    }

    // NEP-141

    #[payable]
    pub fn ft_transfer(&mut self, receiver_id: AccountId, amount: U128, memo: Option<Memo>) {
        assert_one_yocto();
        let sender_id = env::predecessor_account_id();
        self.transfer(&sender_id, &receiver_id, amount.0, memo.as_deref());
    }

    /// Transfers `amount` to `receiver_id`, calls its `ft_on_transfer` with
    /// `msg`, and refunds what it returns as unused. Resolves to the amount
    /// the receiver kept.
    #[payable]
    pub async fn ft_transfer_call(
        &mut self,
        receiver_id: AccountId,
        amount: U128,
        memo: Option<Memo>,
        msg: Msg,
    ) -> U128 {
        assert_one_yocto();
        let sender_id = env::predecessor_account_id();
        self.transfer(&sender_id, &receiver_id, amount.0, memo.as_deref());

        let unused = match ext_ft_receiver::ext_awaitable(receiver_id.clone())
            .ft_on_transfer(sender_id.clone(), amount, msg)
            .await
        {
            Ok(Ok(unused)) => unused.0.min(amount.0),
            // The receiver reverted, or answered with something that isn't
            // an amount: it used none.
            Ok(Err(_)) | Err(_) => amount.0,
        };
        U128(amount.0 - self.refund(&receiver_id, &sender_id, unused))
    }

    pub fn ft_total_supply(&self) -> U128 {
        U128(self.total_supply)
    }

    pub fn ft_balance_of(&self, account_id: AccountId) -> U128 {
        U128(self.accounts.get(&account_id).copied().unwrap_or(0))
    }

    // NEP-148

    pub fn ft_metadata(&self) -> FungibleTokenMetadata {
        self.metadata.clone()
    }

    // NEP-145. An account's storage costs a fixed amount, so there is never
    // anything to withdraw beyond it.

    /// Registers `account_id` (the caller if `None`), refunding whatever is
    /// attached beyond the registration cost, or all of it if the account is
    /// already registered.
    #[payable]
    pub fn storage_deposit(
        &mut self,
        account_id: Option<AccountId>,
        registration_only: Option<bool>,
    ) -> StorageBalance {
        let _ = registration_only; // there is nothing to deposit beyond registration
        let account_id = account_id.unwrap_or_else(env::predecessor_account_id);
        let attached = env::attached_deposit();
        let refund = if self.accounts.contains_key(&account_id) {
            attached
        } else {
            let cost = self.storage_cost();
            require!(attached >= cost, "The attached deposit is less than the minimum storage balance");
            self.accounts.insert(account_id, 0);
            attached.saturating_sub(cost)
        };
        if !refund.is_zero() {
            Promise::new(env::predecessor_account_id()).transfer(refund).detach();
        }
        self.storage_balance()
    }

    /// Nothing is ever available to withdraw: `amount` must be `None` or 0.
    #[payable]
    pub fn storage_withdraw(&mut self, amount: Option<U128>) -> StorageBalance {
        assert_one_yocto();
        let account_id = env::predecessor_account_id();
        require!(
            self.accounts.contains_key(&account_id),
            format!("The account {account_id} is not registered")
        );
        require!(amount.is_none_or(|a| a.0 == 0), "The amount is greater than the available storage balance");
        self.storage_balance()
    }

    /// Unregisters the caller and returns its storage deposit. With a
    /// balance, it refuses unless `force`, which burns the balance.
    #[payable]
    pub fn storage_unregister(&mut self, force: Option<bool>) -> bool {
        assert_one_yocto();
        let account_id = env::predecessor_account_id();
        let Some(&balance) = self.accounts.get(&account_id) else {
            return false;
        };
        require!(
            balance == 0 || force == Some(true),
            "Can't unregister the account with a positive balance without force"
        );
        self.accounts.remove(&account_id);
        if balance > 0 {
            self.total_supply -= balance;
            emit("ft_burn", json!({ "owner_id": account_id, "amount": U128(balance), "memo": "unregister" }));
        }
        Promise::new(account_id).transfer(self.storage_cost().saturating_add(ONE_YOCTO)).detach();
        true
    }

    pub fn storage_balance_bounds(&self) -> StorageBalanceBounds {
        let cost = U128(self.storage_cost().as_yoctonear());
        StorageBalanceBounds { min: cost, max: Some(cost) }
    }

    pub fn storage_balance_of(&self, account_id: AccountId) -> Option<StorageBalance> {
        self.accounts.contains_key(&account_id).then(|| self.storage_balance())
    }
}

impl Token {
    fn transfer(&mut self, sender_id: &AccountId, receiver_id: &AccountId, amount: u128, memo: Option<&str>) {
        require!(sender_id != receiver_id, "Sender and receiver should be different");
        require!(amount > 0, "The amount should be a positive number");
        self.withdraw(sender_id, amount);
        self.deposit(receiver_id, amount);
        emit(
            "ft_transfer",
            json!({ "old_owner_id": sender_id, "new_owner_id": receiver_id, "amount": U128(amount), "memo": memo }),
        );
    }

    /// Moves back what the receiver didn't use, as much of it as the
    /// receiver still holds (it may have spent some while `ft_on_transfer`
    /// ran). If the sender has unregistered meanwhile, the refund is burned.
    /// Returns the amount refunded.
    fn refund(&mut self, receiver_id: &AccountId, sender_id: &AccountId, unused: u128) -> u128 {
        let refund = unused.min(self.accounts.get(receiver_id).copied().unwrap_or(0));
        if refund == 0 {
            return 0;
        }
        self.withdraw(receiver_id, refund);
        if self.accounts.contains_key(sender_id) {
            self.deposit(sender_id, refund);
            emit(
                "ft_transfer",
                json!({ "old_owner_id": receiver_id, "new_owner_id": sender_id, "amount": U128(refund), "memo": "refund" }),
            );
        } else {
            self.total_supply -= refund;
            emit("ft_burn", json!({ "owner_id": receiver_id, "amount": U128(refund), "memo": "refund" }));
        }
        refund
    }

    fn mint(&mut self, account_id: &AccountId, amount: u128, memo: Option<&str>) {
        self.deposit(account_id, amount);
        self.total_supply =
            self.total_supply.checked_add(amount).unwrap_or_else(|| env::panic_str("Total supply overflow"));
        emit("ft_mint", json!({ "owner_id": account_id, "amount": U128(amount), "memo": memo }));
    }

    fn withdraw(&mut self, account_id: &AccountId, amount: u128) {
        let balance = self.balance(account_id);
        let Some(left) = balance.checked_sub(amount) else {
            env::panic_str("The account doesn't have enough balance");
        };
        self.accounts.insert(account_id.clone(), left);
    }

    fn deposit(&mut self, account_id: &AccountId, amount: u128) {
        let balance = self.balance(account_id);
        let Some(total) = balance.checked_add(amount) else {
            env::panic_str("Balance overflow");
        };
        self.accounts.insert(account_id.clone(), total);
    }

    fn balance(&self, account_id: &AccountId) -> u128 {
        match self.accounts.get(account_id) {
            Some(&balance) => balance,
            None => env::panic_str(&format!("The account {account_id} is not registered")),
        }
    }

    fn storage_cost(&self) -> NearToken {
        env::storage_byte_cost().saturating_mul(u128::from(self.account_storage))
    }

    fn storage_balance(&self) -> StorageBalance {
        StorageBalance { total: U128(self.storage_cost().as_yoctonear()), available: U128(0) }
    }

    /// The storage an account with the longest possible id takes.
    fn measure_account_storage(&mut self) -> u64 {
        let before = env::storage_usage();
        let longest: AccountId = "a".repeat(64).parse().unwrap();
        self.accounts.insert(longest.clone(), u128::MAX);
        self.accounts.flush();
        let used = env::storage_usage() - before;
        self.accounts.remove(&longest);
        self.accounts.flush();
        used
    }
}

/// Logs a NEP-300 event.
fn emit(event: &str, data: near_sdk::serde_json::Value) {
    env::log_str(&format!(
        "EVENT_JSON:{}",
        json!({ "standard": "nep141", "version": "1.0.0", "event": event, "data": [data] })
    ));
}
