//! Probe contract for near-flow's failure semantics in sandbox tests: a
//! panicking step reverts alone, `Err` in a later step commits it, and the
//! flow's locks are released on every exit.

use near_flow::prelude::*;
use near_sdk::json_types::U128;
use near_sdk::{env, near, AccountId, PanicOnDefault};

#[near_flow::ext]
trait Token {
    fn ft_balance_of(&self, account_id: AccountId) -> U128;
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct Probe {
    reserved: u128,
    refunded: u128,
    writes: u64,
    locks: Locks<AccountId>,
}

#[near_flow::flows]
#[near]
impl Probe {
    #[init]
    pub fn new() -> Self {
        Self { reserved: 0, refunded: 0, writes: 0, locks: Locks::new(b"l".to_vec()) }
    }

    /// `(reserved, refunded, writes)`.
    pub fn state(&self) -> (U128, U128, u64) {
        (U128(self.reserved), U128(self.refunded), self.writes)
    }

    pub fn is_locked(&self, token: AccountId) -> bool {
        self.locks.is_locked(&token)
    }

    /// Reserves `amount`, reads the token balance, then ends according to
    /// `end`: "ok", "err" or "panic". If the read reverts, the reservation is
    /// undone in the `else` branch.
    pub async fn reserve_and_check(
        &mut self,
        token: AccountId,
        amount: U128,
        end: String,
    ) -> Result<U128, String> {
        self.locks.acquire(&token).map_err(|e| e.to_string())?;
        self.reserved += amount.0;

        let Ok(held) = Token::at(&token).ft_balance_of(env::current_account_id()).await else {
            self.reserved -= amount.0;
            self.refunded += amount.0;
            return Err("probe: balance read reverted".into());
        };

        // Committed on `Ok` and `Err`, reverted with a panic.
        self.writes += 1;
        match end.as_str() {
            "panic" => env::panic_str("probe: panicking after the await"),
            "err" => Err("probe: asked to fail".into()),
            _ => held.map_err(|e| e.to_string()),
        }
    }
}
