use std::marker::PhantomData;

use borsh::{BorshDeserialize, BorshSerialize};
use near_sdk::{env, IntoStorageKey};

use crate::__private::{current_flow, current_flow_or_allocate, in_flow};

/// Mutual exclusion across `.await`s.
///
/// `acquire(&k)` records the current flow as the holder of `k`. Locks are
/// released when the flow ends: by generated exit code when it returns `Ok`
/// or `Err`, and by the finalizer when a step panics. Because locks are keyed
/// by flow id in storage, release needs no handle in the flow's locals;
/// [`Locks::release`] frees one early.
///
/// Lock state lives in contract storage (so other transactions see it and
/// storage staking applies), under the given prefix.
#[derive(BorshSerialize, BorshDeserialize)]
pub struct Locks<K> {
    prefix: Vec<u8>,
    #[borsh(skip)]
    _key: PhantomData<fn(K)>,
}

/// Returned by [`Locks::acquire`] when the key is already held by another
/// flow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Locked {
    /// Block timestamp (ns) at which the current holder acquired the lock.
    pub acquired_at: u64,
    /// Block timestamp (ns) after which the lock may be taken over.
    pub expires_at: Option<u64>,
}

impl std::fmt::Display for Locked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "locked since {}", self.acquired_at)
    }
}

impl std::error::Error for Locked {}

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
struct LockRecord {
    holder: u64,
    acquired_at: u64,
    expires_at: Option<u64>,
}

impl LockRecord {
    fn live(&self, now: u64) -> bool {
        !self.expires_at.is_some_and(|t| now >= t)
    }
}

fn read_record(storage_key: &[u8]) -> Option<LockRecord> {
    env::storage_read(storage_key).and_then(|b| LockRecord::try_from_slice(&b).ok())
}

/// Storage key of the list of lock keys a flow holds (across all `Locks`).
fn held_key(flow: u64) -> Vec<u8> {
    let mut k = b"__nf:held:".to_vec();
    k.extend_from_slice(&flow.to_le_bytes());
    k
}

fn read_held(flow: u64) -> Vec<Vec<u8>> {
    env::storage_read(&held_key(flow))
        .and_then(|b| Vec::<Vec<u8>>::try_from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_held(flow: u64, held: &[Vec<u8>]) {
    if held.is_empty() {
        env::storage_remove(&held_key(flow));
    } else {
        env::storage_write(&held_key(flow), &borsh::to_vec(held).unwrap());
    }
}

fn release_key(flow: u64, storage_key: &[u8]) {
    if read_record(storage_key).is_some_and(|r| r.holder == flow) {
        env::storage_remove(storage_key);
    }
}

/// Releases every lock held by `flow`. Called when the flow ends.
pub(crate) fn release_flow(flow: u64) {
    if flow == 0 {
        return;
    }
    let held = read_held(flow);
    if held.is_empty() {
        return;
    }
    for key in &held {
        release_key(flow, key);
    }
    write_held(flow, &[]);
}

impl<K> Locks<K> {
    pub fn new<S: IntoStorageKey>(prefix: S) -> Self {
        Self { prefix: prefix.into_storage_key(), _key: PhantomData }
    }
}

impl<K: BorshSerialize> Locks<K> {
    fn storage_key(&self, key: &K) -> Vec<u8> {
        let mut k = self.prefix.clone();
        key.serialize(&mut k).expect("near-flow: failed to serialize lock key");
        k
    }

    /// Acquires `key` for the current flow, with no expiry. Acquiring a key
    /// the flow already holds succeeds.
    ///
    /// Panics outside flow code (an `async fn` in `#[flows]`).
    pub fn acquire(&mut self, key: &K) -> Result<(), Locked> {
        self.acquire_inner(key, None)
    }

    /// Like [`Locks::acquire`]; once `expires_after_ns` have passed, another
    /// flow may take the lock over. A recovery backstop, not a substitute for
    /// the flow ending.
    pub fn acquire_with_expiry(&mut self, key: &K, expires_after_ns: u64) -> Result<(), Locked> {
        self.acquire_inner(key, Some(expires_after_ns))
    }

    fn acquire_inner(&mut self, key: &K, expires_after_ns: Option<u64>) -> Result<(), Locked> {
        if !in_flow() {
            env::panic_str(
                "near-flow: `Locks::acquire` called outside flow code; nothing would release the lock",
            );
        }
        let storage_key = self.storage_key(key);
        let now = env::block_timestamp();
        let current = current_flow();
        if let Some(rec) = read_record(&storage_key) {
            if rec.live(now) {
                if current != 0 && rec.holder == current {
                    return Ok(());
                }
                return Err(Locked { acquired_at: rec.acquired_at, expires_at: rec.expires_at });
            }
        }
        let flow = current_flow_or_allocate();
        let rec = LockRecord {
            holder: flow,
            acquired_at: now,
            expires_at: expires_after_ns.map(|d| now.saturating_add(d)),
        };
        env::storage_write(&storage_key, &borsh::to_vec(&rec).unwrap());
        let mut held = read_held(flow);
        if !held.contains(&storage_key) {
            held.push(storage_key);
        }
        write_held(flow, &held);
        Ok(())
    }

    /// Releases `key` early, if the current flow holds it.
    pub fn release(&mut self, key: &K) {
        let flow = current_flow();
        if flow == 0 {
            return;
        }
        let storage_key = self.storage_key(key);
        release_key(flow, &storage_key);
        let mut held = read_held(flow);
        held.retain(|k| k != &storage_key);
        write_held(flow, &held);
    }

    /// Whether `key` is currently held (and not expired).
    pub fn is_locked(&self, key: &K) -> bool {
        read_record(&self.storage_key(key)).is_some_and(|r| r.live(env::block_timestamp()))
    }

    /// Removes a lock regardless of its holder: an administrative recovery
    /// path.
    pub fn force_release(&mut self, key: &K) {
        env::storage_remove(&self.storage_key(key));
    }
}
