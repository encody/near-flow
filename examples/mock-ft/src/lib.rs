//! A minimal fungible token for sandbox tests. Not NEP-141 compliant: no
//! storage management, and `ft_transfer` fails on purpose for amount 13.

use std::collections::BTreeMap;

use near_sdk::json_types::U128;
use near_sdk::{env, near, require, AccountId, Gas, NearToken, PanicOnDefault, Promise};

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct MockFt {
    balances: BTreeMap<AccountId, u128>,
}

#[near]
impl MockFt {
    #[init]
    pub fn new() -> Self {
        Self { balances: BTreeMap::new() }
    }

    pub fn mint(&mut self, account_id: AccountId, amount: U128) {
        *self.balances.entry(account_id).or_insert(0) += amount.0;
    }

    pub fn ft_balance_of(&self, account_id: AccountId) -> U128 {
        U128(self.balances.get(&account_id).copied().unwrap_or(0))
    }

    #[payable]
    pub fn ft_transfer(&mut self, receiver_id: AccountId, amount: U128, memo: Option<String>) {
        let _ = memo;
        require!(env::attached_deposit() == NearToken::from_yoctonear(1), "requires 1 yocto");
        require!(amount.0 != 13, "unlucky amount");
        let sender = env::predecessor_account_id();
        let from = self.balances.entry(sender).or_insert(0);
        require!(*from >= amount.0, "insufficient balance");
        *from -= amount.0;
        *self.balances.entry(receiver_id).or_insert(0) += amount.0;
    }

    /// Moves `amount` from the caller to `receiver_id` and notifies it with
    /// `ft_on_transfer` (no refund handling).
    pub fn deposit(&mut self, receiver_id: AccountId, amount: U128) -> Promise {
        let sender = env::predecessor_account_id();
        let from = self.balances.entry(sender.clone()).or_insert(0);
        require!(*from >= amount.0, "insufficient balance");
        *from -= amount.0;
        *self.balances.entry(receiver_id.clone()).or_insert(0) += amount.0;
        Promise::new(receiver_id).function_call(
            "ft_on_transfer",
            near_sdk::serde_json::to_vec(&near_sdk::serde_json::json!({
                "sender_id": sender,
                "amount": amount,
                "msg": "",
            }))
            .unwrap(),
            NearToken::from_yoctonear(0),
            Gas::from_tgas(20),
        )
    }
}
