//! Example: an exchange that holds NEP-141 balances for its users and lets
//! them withdraw, written with near-flow.

use std::collections::BTreeMap;

use near_flow::prelude::*;
use near_sdk::json_types::U128;
use near_sdk::{env, near, AccountId, PanicOnDefault, PromiseOrValue};

#[near_flow::ext(json)]
trait FungibleToken {
    #[payable]
    fn ft_transfer(&mut self, receiver_id: AccountId, amount: U128, memo: Option<String>);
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
/// error (nothing is compensated either way).
impl From<Unreadable> for AuditError {
    fn from(e: Unreadable) -> Self {
        AuditError::Unreadable(e)
    }
}

/// A debit from a user's balance. As a `Guard<Withdrawal>` it is refunded
/// automatically if the flow that made it fails.
#[near(serializers = [borsh])]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Withdrawal {
    pub user: AccountId,
    pub token: AccountId,
    pub amount: u128,
}

impl Compensate for Withdrawal {
    type Contract = Exchange;

    fn compensate(self, c: &mut Exchange) {
        c.credit(&self.user, &self.token, self.amount);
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

    /// Sends `amount` of `token` to the caller. If the transfer reverts, the
    /// debit is refunded automatically.
    pub async fn withdraw(&mut self, token: AccountId, amount: U128) -> Result<U128, WithdrawError> {
        let user = env::predecessor_account_id();
        let _w = self.debit(&user, &token, amount.0)?; // Guard<Withdrawal>: the refund is armed

        FungibleToken::at(&token)
            .ft_transfer(user, amount, None)
            .deposit(ONE_YOCTO)
            .await // receipt boundary; `_w` travels with the flow
            .map_err(|Reverted| WithdrawError::TransferFailed)?; // reverted: `_w` is refunded automatically

        Ok(amount) // kept: the tokens left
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
            let held = FungibleToken::at(&token)
                .ft_balance_of(env::current_account_id())
                .await
                .map_err(|Reverted| WithdrawError::BalanceCheckFailed)?;
            match held {
                Ok(held) => held.0,
                // The query committed but its answer is unreadable: refuse.
                Err(_unreadable) => return Err(WithdrawError::BalanceCheckFailed),
            }
        } else {
            u128::MAX
        };
        if held < amount.0 {
            return Err(WithdrawError::InsufficientLiquidity);
        }

        // `self` was reloaded after the `.await` above; the balance check
        // happens here, after it.
        let w = self.debit(&user, &token, amount.0)?;
        let res = FungibleToken::at(&token).ft_transfer(user, amount, None).deposit(ONE_YOCTO).await;
        if res.is_err() {
            // Explicit resolution, equivalent to what `?` would trigger.
            w.compensate(self);
            return Err(WithdrawError::TransferFailed);
        }
        Ok(U128(w.commit().amount))
    }

    /// Reads the exchange's holdings of two tokens in parallel. Only one
    /// audit of `token_a` may run at a time.
    pub async fn audit(
        &mut self,
        token_a: AccountId,
        token_b: AccountId,
    ) -> Result<(U128, U128), AuditError> {
        // A lock guard is released on every exit (`Ok`, `Err` or panic).
        let _lock = self.audits.acquire(&token_a).map_err(|_| AuditError::Busy)?;
        let me = env::current_account_id();
        let (a, b) = join!(
            FungibleToken::at(&token_a).ft_balance_of(me.clone()),
            FungibleToken::at(&token_b).ft_balance_of(me),
        )
        .await;
        Ok((a??, b??))
    }

    /// The exchange's own balance of `token`, read with a tail call: the
    /// caller receives the token contract's answer directly.
    pub async fn holdings(&mut self, token: AccountId) -> U128 {
        return FungibleToken::at(&token).ft_balance_of(env::current_account_id()).forward();
    }
}

impl Exchange {
    /// The only way to debit returns the guard, so a debit cannot exist
    /// without its refund armed.
    fn debit(
        &mut self,
        user: &AccountId,
        token: &AccountId,
        amount: u128,
    ) -> Result<Guard<Withdrawal>, WithdrawError> {
        let key = (user.clone(), token.clone());
        let balance = self.balances.get(&key).copied().unwrap_or(0);
        if balance < amount {
            return Err(WithdrawError::InsufficientBalance);
        }
        self.balances.insert(key, balance - amount);
        Ok(Withdrawal { user: user.clone(), token: token.clone(), amount }.guard())
    }

    fn credit(&mut self, user: &AccountId, token: &AccountId, amount: u128) {
        *self.balances.entry((user.clone(), token.clone())).or_insert(0) += amount;
    }

    /// For tests.
    pub fn credit_for_test(&mut self, user: &AccountId, token: &AccountId, amount: u128) {
        self.credit(user, token, amount);
    }
}
