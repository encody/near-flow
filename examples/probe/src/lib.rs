//! Probe contract for near-flow's failure semantics in sandbox tests: a
//! panicking step reverts alone, `Err` in a later step commits it, and the
//! flow's locks are released on every exit.

use near_flow::prelude::*;
use near_sdk::json_types::U128;
use near_sdk::{env, near, AccountId, PanicOnDefault};

#[near_flow::ext(ext_token)]
pub trait Token {
    fn ft_balance_of(&self, account_id: AccountId) -> U128;
}

/// Derives its bound through near-flow's re-export, with no dependency on
/// `borsh-bounded`.
#[near(serializers = [borsh])]
#[derive(MaxBorshSize)]
pub struct Reading {
    pub token: AccountId,
    pub amount: U128,
}

const _: () = assert!(<Reading as MaxBorshSize>::MAX_BORSH_SIZE == 68 + 16);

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

    /// The sandbox tests deploy the probe's code onto another contract in one
    /// transaction with this call, to show a refused upgrade is undone.
    #[private]
    pub fn migrate() {
        near_flow::drain::assert_drained();
        near_flow::drain::stop();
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
        end: BoundedString<8>,
    ) -> Result<U128, String> {
        self.locks.acquire(&token).map_err(|e| e.to_string())?;
        self.reserved += amount.0;

        let Ok(held) = ext_token::ext_awaitable(token.clone()).ft_balance_of(env::current_account_id()).await
        else {
            self.reserved -= amount.0;
            self.refunded += amount.0;
            return Err("probe: balance read reverted".into());
        };

        // Committed on `Ok` and `Err`, reverted with a panic.
        self.writes += 1;
        match &*end {
            "panic" => env::panic_str("probe: panicking after the await"),
            "err" => Err("probe: asked to fail".into()),
            _ => held.map_err(|e| e.to_string()),
        }
    }

    /// Three sequential awaits: finalizers nest three deep and unwind.
    pub async fn three_reads(&mut self, token: AccountId) -> Result<U128, String> {
        let me = env::current_account_id();
        let Ok(Ok(a)) = ext_token::ext_awaitable(token.clone()).ft_balance_of(me.clone()).await else {
            return Err("read 1 failed".into());
        };
        let Ok(Ok(b)) = ext_token::ext_awaitable(token.clone()).ft_balance_of(me.clone()).await else {
            return Err("read 2 failed".into());
        };
        let Ok(Ok(c)) = ext_token::ext_awaitable(token).ft_balance_of(me).await else {
            return Err("read 3 failed".into());
        };
        Ok(U128(a.0 + b.0 + c.0))
    }

    /// Sums the token balances of `accounts`, read one after another.
    pub async fn balances_in_turn(
        &mut self,
        token: AccountId,
        accounts: Vec<AccountId>,
    ) -> Result<U128, String> {
        let mut total = 0u128;
        #[max_iterations(5)]
        for account in accounts {
            let Ok(Ok(balance)) = ext_token::ext_awaitable(token.clone()).ft_balance_of(account).await else {
                return Err("a read failed".into());
            };
            total += balance.0;
        }
        Ok(U128(total))
    }

    /// Reads the balances of the accounts not in `skip`, at most two loop
    /// iterations in all: with every account skipped, the loop reaches its
    /// bound and the flow ends in its first receipt.
    pub async fn balances_except(
        &mut self,
        token: AccountId,
        accounts: Vec<AccountId>,
        skip: BoundedVec<AccountId, 8>,
    ) -> Result<U128, String> {
        let mut total = 0u128;
        #[max_iterations(2)]
        for account in accounts {
            if skip.contains(&account) {
                continue;
            }
            let Ok(Ok(balance)) = ext_token::ext_awaitable(token.clone()).ft_balance_of(account).await else {
                return Err("a read failed".into());
            };
            total += balance.0;
        }
        Ok(U128(total))
    }

    /// The same, read all at once.
    pub async fn balances_at_once(
        &mut self,
        token: AccountId,
        accounts: Vec<AccountId>,
    ) -> Result<U128, String> {
        let reads = join_at_most::<5, _>(
            accounts.into_iter().map(|a| ext_token::ext_awaitable(token.clone()).ft_balance_of(a)),
        )
        .await;
        let mut total = 0u128;
        for read in reads {
            let Ok(Ok(balance)) = read else { return Err("a read failed".into()) };
            total += balance.0;
        }
        Ok(U128(total))
    }

    /// An `.await`, then a tail call: the forwarded result goes through
    /// `__flow_wrap` and the finalizer back to the caller.
    pub async fn read_then_forward(&mut self, token: AccountId, forward_to: AccountId) -> U128 {
        let me = env::current_account_id();
        let _ = ext_token::ext_awaitable(token).ft_balance_of(me.clone()).await;
        self.writes += 1;
        return ext_token::ext_awaitable(forward_to).ft_balance_of(me).forward();
    }
}

/// Reports every receipt above 1% of its reservation, so that sandbox tests
/// see production's near-reservation reports.
#[near_flow::flows(report_gas_above_percent = 1)]
#[near]
impl Probe {
    /// Two reads: step 1's report arrives in step 2's first line, step 2's in
    /// a `__flow_note` receipt as the flow ends there.
    pub async fn reported_reads(&mut self, token: AccountId) -> U128 {
        let me = env::current_account_id();
        let a = ext_token::ext_awaitable(token.clone()).ft_balance_of(me.clone()).await;
        let b = ext_token::ext_awaitable(token).ft_balance_of(me).await;
        U128(a.ok().and_then(Result::ok).map_or(0, |v| v.0) + b.ok().and_then(Result::ok).map_or(0, |v| v.0))
    }

    /// A read, then `Err`: step 1's report goes in a `__flow_note` receipt as
    /// the flow fails there.
    pub async fn reported_failure(&mut self, token: AccountId) -> Result<U128, String> {
        let _ = ext_token::ext_awaitable(token).ft_balance_of(env::current_account_id()).await;
        Err("probe: asked to fail".to_owned())
    }

    /// A read, then a tail call: step 1's report goes in a `__flow_note`
    /// receipt beside `__flow_wrap`.
    pub async fn reported_forward(&mut self, token: AccountId) -> U128 {
        let me = env::current_account_id();
        let _ = ext_token::ext_awaitable(token.clone()).ft_balance_of(me.clone()).await;
        return ext_token::ext_awaitable(token).ft_balance_of(me).forward();
    }
}
