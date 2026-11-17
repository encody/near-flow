//! Probe contract for near-flow's failure semantics in sandbox tests: guards
//! are kept on `Ok`, compensated on `Err` (same receipt) and on a panic (by
//! the finalizer), and lock guards are released on every exit.

use near_flow::prelude::*;
use near_sdk::json_types::U128;
use near_sdk::{env, near, AccountId, PanicOnDefault};

#[near_flow::ext]
trait Token {
    fn ft_balance_of(&self, account_id: AccountId) -> U128;
}

/// An amount set aside for the duration of a flow.
#[near(serializers = [borsh])]
pub struct Reserved {
    amount: u128,
}

impl Compensate for Reserved {
    type Contract = Probe;
    fn compensate(self, c: &mut Probe) {
        c.reserved -= self.amount;
        c.compensated += self.amount;
    }
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct Probe {
    reserved: u128,
    compensated: u128,
    writes: u64,
    locks: Locks<AccountId>,
}

#[near_flow::flows]
#[near]
impl Probe {
    #[init]
    pub fn new() -> Self {
        Self { reserved: 0, compensated: 0, writes: 0, locks: Locks::new(b"l".to_vec()) }
    }

    /// `(reserved, compensated, writes)`.
    pub fn state(&self) -> (U128, U128, u64) {
        (U128(self.reserved), U128(self.compensated), self.writes)
    }

    pub fn is_locked(&self, token: AccountId) -> bool {
        self.locks.is_locked(&token)
    }

    /// Reserves `amount`, reads the token balance, then ends according to
    /// `end`: "ok", "err" or "panic".
    pub async fn reserve_and_check(
        &mut self,
        token: AccountId,
        amount: U128,
        end: String,
    ) -> Result<U128, String> {
        let _lock = self.locks.acquire(&token).map_err(|e| e.to_string())?;
        self.reserved += amount.0;
        let _r = Reserved { amount: amount.0 }.guard();

        let held = Token::at(&token)
            .ft_balance_of(env::current_account_id())
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;

        // Committed on `Ok` and `Err`, reverted with a panic.
        self.writes += 1;
        match end.as_str() {
            "panic" => env::panic_str("probe: panicking after the await"),
            "err" => Err("probe: asked to fail".into()),
            _ => Ok(held),
        }
    }
}
