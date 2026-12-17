//! Probe contract for near-flow's failure semantics in sandbox tests: a
//! panicking step reverts alone, and `Err` in a later step commits it.

use near_flow::prelude::*;
use near_flow_ext_mpc_signer::{self as mpc, ext_mpc_signer, Payload, SignRequest, SignatureResponse};
use near_sdk::json_types::U128;
use near_sdk::{env, near, AccountId, Gas, PanicOnDefault};

#[near_flow::ext(ext_token)]
pub trait Token {
    fn ft_balance_of(&self, account_id: AccountId) -> U128;
}

/// The probe itself, for a flow that awaits a call to itself.
#[near_flow::ext(ext_probe)]
pub trait SelfProbe {
    /// A flow: its entry demands its minimum, about 13.1 Tgas as its
    /// refusal states, more than it burns (ADR 0010).
    #[reserve_gas(Gas::from_tgas(14))]
    fn descend(&mut self, depth: u32) -> u32;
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
}

#[near_flow::flow]
#[near]
impl Probe {
    #[init]
    pub fn new() -> Self {
        Self { reserved: 0, refunded: 0, writes: 0 }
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

    /// How many flows are in flight: 0 once every flow has ended.
    pub fn in_flight(&self) -> u32 {
        near_flow::drain::in_flight().len() as u32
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

    /// Asks `signer` (the MPC signer, or the sandbox's mock of it) to sign
    /// `hash`, counts a write, and returns the signature's `s`. The answer
    /// comes through yield/resume, some blocks after the request.
    pub async fn sign_hash(
        &mut self,
        signer: AccountId,
        hash: [u8; 32],
    ) -> Result<BoundedString<64>, String> {
        let request =
            SignRequest { path: "probe".try_into().unwrap(), payload: Payload::ecdsa(hash), domain_id: 0 };
        let Ok(Ok(SignatureResponse::Secp256k1 { s, .. })) =
            ext_mpc_signer::ext_awaitable(signer).sign(request).deposit(mpc::SIGN_DEPOSIT).await
        else {
            return Err("not signed".into());
        };
        self.writes += 1;
        Ok(s.scalar)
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
        // The first five, as the loop above reads.
        let first = BoundedVec::<AccountId, 5>::truncating(accounts);
        let reads =
            join_all::<5, _>(first.map(|a| ext_token::ext_awaitable(token.clone()).ft_balance_of(a))).await;
        let mut total = 0u128;
        for read in reads {
            let Ok(Ok(balance)) = read else { return Err("a read failed".into()) };
            total += balance.0;
        }
        Ok(U128(total))
    }

    /// Recursion: awaits a call to itself, `depth` levels deep, with gas
    /// reserved for 4 levels below this one: its call comes back to itself
    /// 3 times. Returns how many levels below this one ran: a level whose
    /// call to the next fails counts none below it. The base case ends it,
    /// not the depth.
    pub async fn descend(&mut self, depth: u32) -> u32 {
        if depth == 0 {
            return 0;
        }
        match ext_probe::ext_awaitable(env::current_account_id())
            .descend(depth - 1)
            .reserve_depth::<3>()
            .await
        {
            Ok(Ok(below)) => below + 1,
            _ => 0,
        }
    }

    /// Awaits another flow, `descend(0)`, which makes no call: `None` if the
    /// call failed.
    pub async fn ask_flow(&mut self, target: AccountId) -> Option<u32> {
        match ext_probe::ext_awaitable(target).descend(0).await {
            Ok(Ok(levels)) => Some(levels),
            _ => None,
        }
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

/// A unit enum, one byte in Borsh.
#[near(serializers = [borsh, json])]
#[derive(Clone, Copy)]
pub enum Unit {
    A,
    B,
}

/// Methods that only decode their arguments, and one that encodes values,
/// for measuring the cost per byte of shapes that are costly per byte.
#[near]
impl Probe {
    pub fn decode_json_digits(&self, v: Vec<u8>) -> u32 {
        v.len() as u32
    }

    pub fn decode_json_strings(&self, v: Vec<String>) -> u32 {
        v.len() as u32
    }

    pub fn decode_json_escapes(&self, v: String) -> u32 {
        v.len() as u32
    }

    pub fn decode_json_map(&self, v: std::collections::BTreeMap<String, u8>) -> u32 {
        v.len() as u32
    }

    pub fn decode_json_arrays(&self, v: Vec<Vec<u8>>) -> u32 {
        v.len() as u32
    }

    pub fn decode_json_units(&self, v: Vec<Unit>) -> u32 {
        v.len() as u32
    }

    pub fn decode_json_u128s(&self, v: Vec<U128>) -> u32 {
        v.len() as u32
    }

    pub fn decode_borsh_bytes(&self, #[serializer(borsh)] v: Vec<u8>) -> u32 {
        v.len() as u32
    }

    pub fn decode_borsh_options(&self, #[serializer(borsh)] v: Vec<Option<u8>>) -> u32 {
        v.len() as u32
    }

    pub fn decode_borsh_strings(&self, #[serializer(borsh)] v: Vec<String>) -> u32 {
        v.len() as u32
    }

    pub fn decode_borsh_bools(&self, #[serializer(borsh)] v: Vec<bool>) -> u32 {
        v.len() as u32
    }

    pub fn decode_borsh_units(&self, #[serializer(borsh)] v: Vec<Unit>) -> u32 {
        v.len() as u32
    }

    pub fn decode_borsh_blobs(&self, #[serializer(borsh)] v: Vec<Vec<u8>>) -> u32 {
        v.len() as u32
    }

    pub fn decode_borsh_set(&self, #[serializer(borsh)] v: std::collections::BTreeSet<u16>) -> u32 {
        v.len() as u32
    }

    /// Encodes `n` items of `shape` in Borsh and in JSON: each one's length
    /// and gas.
    pub fn encode(&self, shape: String, n: u32) -> [u64; 4] {
        fn cost<T: near_sdk::borsh::BorshSerialize + near_sdk::serde::Serialize>(v: T) -> [u64; 4] {
            let gas = || env::used_gas().as_gas();
            let start = gas();
            let borsh = near_sdk::borsh::to_vec(&v).unwrap().len() as u64;
            let mid = gas();
            let json = near_sdk::serde_json::to_vec(&v).unwrap().len() as u64;
            [borsh, mid - start, json, gas() - mid]
        }
        let n = n as usize;
        match shape.as_str() {
            "digits" => cost(vec![1u8; n]),
            "strings" => cost(vec![String::new(); n]),
            "options" => cost(vec![Some(1u8); n]),
            "arrays" => cost(vec![Vec::<u8>::new(); n]),
            "units" => cost(vec![Unit::A; n]),
            "bools" => cost(vec![true; n]),
            "set" => cost((0..n as u16).collect::<std::collections::BTreeSet<u16>>()),
            "u128s" => cost(vec![U128(u128::MAX); n]),
            _ => env::panic_str("unknown shape"),
        }
    }
}

/// Reports every receipt above 1% of its reservation, so that sandbox tests
/// see production's near-reservation reports.
#[near_flow::flow(report_gas_above_percent = 1)]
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
