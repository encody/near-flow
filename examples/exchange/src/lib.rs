//! Example: an exchange that holds NEP-141 balances for its users and lets
//! them withdraw, written with near-flow.

use std::collections::BTreeMap;

use near_flow::prelude::*;
use near_sdk::json_types::U128;
use near_sdk::{env, near, AccountId, Gas, PanicOnDefault, PromiseOrValue};

#[near_flow::ext(ext_ft)] // wraps near-sdk's #[ext_contract(ext_ft)]
pub trait FungibleToken {
    // Bounded argument and result types keep the budget to their bounds.
    fn ft_transfer(&mut self, receiver_id: AccountId, amount: U128, memo: Option<BoundedString<256>>);
    fn ft_balance_of(&self, account_id: AccountId) -> U128;
}

#[near(serializers = [json])]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WithdrawError {
    InsufficientBalance,
    InsufficientLiquidity,
    TransferFailed,
    BalanceCheckFailed,
}

#[near(serializers = [json])]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditError {
    Busy,
    Reverted,
    Unreadable(Unreadable),
}

impl From<Reverted> for AuditError {
    fn from(_: Reverted) -> Self {
        AuditError::Reverted
    }
}

/// A deliberate choice, made once: in an audit, an unreadable balance is an
/// error (an audit changes nothing, so there is nothing to undo).
impl From<Unreadable> for AuditError {
    fn from(e: Unreadable) -> Self {
        AuditError::Unreadable(e)
    }
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct Exchange {
    /// (user, token) → amount.
    balances: BTreeMap<(AccountId, AccountId), u128>,
    /// One audit at a time per token.
    audits: Locks<AccountId>,
}

#[near_flow::flows]
#[near]
impl Exchange {
    #[init]
    pub fn new() -> Self {
        Self { balances: BTreeMap::new(), audits: Locks::new(b"a".to_vec()) }
    }

    /// NEP-141 receiver: credits the sender with the tokens it sent.
    pub fn ft_on_transfer(
        &mut self,
        sender_id: AccountId,
        amount: U128,
        msg: String,
    ) -> PromiseOrValue<U128> {
        let _ = msg;
        let token = env::predecessor_account_id();
        self.credit(&sender_id, &token, amount.0);
        PromiseOrValue::Value(U128(0))
    }

    pub fn balance_of(&self, account_id: AccountId, token: AccountId) -> U128 {
        U128(self.balances.get(&(account_id, token)).copied().unwrap_or(0))
    }

    /// Upgrade, step 1: stop new flows. Upgrade with the contract account's
    /// own key, so only it may drain.
    #[private]
    pub fn start_drain(&mut self) {
        near_flow::drain::start();
    }

    /// Upgrade, step 2: poll until true, then deploy.
    pub fn drain_complete(&self) -> bool {
        near_flow::drain::is_complete(near_flow::drain::DEFAULT_STALE_AFTER_BLOCKS)
    }

    /// Upgrade, step 3: deploy the new code in one transaction with a call to
    /// this method. If flows are still in flight it panics, which undoes the
    /// deploy; otherwise flows may start again once the new code is live.
    #[private]
    pub fn migrate() {
        near_flow::drain::assert_drained();
        // A contract whose state changed migrates it here.
        near_flow::drain::stop();
    }

    /// Calls off an upgrade: lets flows start again without deploying.
    #[private]
    pub fn stop_drain(&mut self) {
        near_flow::drain::stop();
    }

    /// Sends `amount` of `token` to the caller, refunding the balance if the
    /// transfer reverts.
    pub async fn withdraw(&mut self, token: AccountId, amount: U128) -> Result<U128, WithdrawError> {
        let user = env::predecessor_account_id();
        self.debit(&user, &token, amount.0)?; // the contract's own balance logic

        let Ok(_) = ext_ft::ext_awaitable(token.clone()) // typed sibling of near-sdk's ext()
            .ft_transfer(user.clone(), amount, None) // pick the method
            .deposit(ONE_YOCTO) // then configure the call
            .gas_hint(Gas::from_tgas(5)) // at least this: `token` is user-supplied, so tests can't see its worst case
            .await
        // receipt boundary; Ok(_): committed, return value ignored
        else {
            self.credit(&user, &token, amount.0); // reverted: refund, in plain sight
            return Err(WithdrawError::TransferFailed);
        };

        Ok(amount) // the tokens left; the debit stands
    }

    /// Like `withdraw`, but when `check_liquidity` is set it first asks the
    /// token how much the exchange holds.
    pub async fn withdraw_checked(
        &mut self,
        token: AccountId,
        amount: U128,
        check_liquidity: bool,
    ) -> Result<U128, WithdrawError> {
        let user = env::predecessor_account_id();
        let held = if check_liquidity {
            // Nothing has changed yet, so there is nothing to undo whichever
            // way the query goes.
            match ext_ft::ext_awaitable(token.clone()).ft_balance_of(env::current_account_id()).await {
                Ok(Ok(held)) => held.0,
                Ok(Err(_unreadable)) => return Err(WithdrawError::BalanceCheckFailed),
                Err(Reverted) => return Err(WithdrawError::BalanceCheckFailed),
            }
        } else {
            u128::MAX
        };
        if held < amount.0 {
            return Err(WithdrawError::InsufficientLiquidity);
        }

        // `self` was reloaded after the `.await` above; the balance check
        // happens here, after it.
        self.debit(&user, &token, amount.0)?;
        let Ok(_) = ext_ft::ext_awaitable(token.clone())
            .ft_transfer(user.clone(), amount, None)
            .deposit(ONE_YOCTO)
            .await
        else {
            self.credit(&user, &token, amount.0);
            return Err(WithdrawError::TransferFailed);
        };
        Ok(amount)
    }

    /// Reads the exchange's holdings of two tokens in parallel. Only one
    /// audit of `token_a` may run at a time; the lock is released when the
    /// flow ends, however it ends.
    pub async fn audit(
        &mut self,
        token_a: AccountId,
        token_b: AccountId,
    ) -> Result<(U128, U128), AuditError> {
        self.audits.acquire(&token_a).map_err(|_| AuditError::Busy)?;
        let me = env::current_account_id();
        let (a, b) = join!(
            ext_ft::ext_awaitable(token_a.clone()).ft_balance_of(me.clone()),
            ext_ft::ext_awaitable(token_b.clone()).ft_balance_of(me),
        )
        .await;
        Ok((a??, b??))
    }

    /// The exchange's own balance of `token`, read with a tail call: the
    /// caller receives the token contract's answer directly.
    pub async fn holdings(&mut self, token: AccountId) -> U128 {
        return ext_ft::ext_awaitable(token).ft_balance_of(env::current_account_id()).forward();
    }

    /// The same read through near-sdk's untyped builder, made awaitable at
    /// the end of the chain with `.returns::<R>()`.
    pub async fn holdings_untyped(&mut self, token: AccountId) -> Result<U128, String> {
        let me = env::current_account_id();
        let Ok(held) = ext_ft::ext(token).ft_balance_of(me).returns::<U128>().await else {
            return Err("balance read reverted".into());
        };
        held.map_err(|e| e.to_string())
    }
}

impl Exchange {
    fn debit(&mut self, user: &AccountId, token: &AccountId, amount: u128) -> Result<(), WithdrawError> {
        let key = (user.clone(), token.clone());
        let balance = self.balances.get(&key).copied().unwrap_or(0);
        if balance < amount {
            return Err(WithdrawError::InsufficientBalance);
        }
        self.balances.insert(key, balance - amount);
        Ok(())
    }

    fn credit(&mut self, user: &AccountId, token: &AccountId, amount: u128) {
        *self.balances.entry((user.clone(), token.clone())).or_insert(0) += amount;
    }

    /// For tests.
    pub fn credit_for_test(&mut self, user: &AccountId, token: &AccountId, amount: u128) {
        self.credit(user, token, amount);
    }
}
