use std::marker::PhantomData;

use borsh::{BorshDeserialize, BorshSerialize};
use near_sdk::{env, IntoStorageKey};

use crate::{Compensate, Guard};

/// Mutual exclusion across `.await`s.
///
/// Lock state lives in contract storage (so other transactions see it and
/// storage staking applies), under the given prefix. Acquiring returns a
/// [`Guard<LockGuard<K>>`]. Lock guards set [`Compensate::ON_OK`], so the
/// lock is released on every exit of the flow: `Ok`, `Err` or a panic (by
/// the finalizer). Release it earlier with
/// [`Guard::release`](Guard#method.release).
///
/// Locks are for mutual exclusion only; they do not carry balances.
#[derive(BorshSerialize, BorshDeserialize)]
pub struct Locks<K> {
    prefix: Vec<u8>,
    #[borsh(skip)]
    _key: PhantomData<fn(K)>,
}

/// Returned by [`Locks::acquire`] when the key is already held.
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

#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
struct LockRecord {
    nonce: u64,
    acquired_at: u64,
    expires_at: Option<u64>,
}

/// Proof of holding a lock. Always wrapped in a [`Guard`].
#[derive(BorshSerialize, BorshDeserialize, Debug, PartialEq, Eq)]
pub struct LockGuard<K> {
    storage_key: Vec<u8>,
    nonce: u64,
    #[borsh(skip)]
    _key: PhantomData<fn(K)>,
}

impl<K> Locks<K> {
    pub fn new<S: IntoStorageKey>(prefix: S) -> Self {
        Self { prefix: prefix.into_storage_key(), _key: PhantomData }
    }

    fn nonce_key(&self) -> Vec<u8> {
        let mut k = self.prefix.clone();
        k.push(0);
        k
    }
}

impl<K: BorshSerialize + 'static> Locks<K> {
    fn storage_key(&self, key: &K) -> Vec<u8> {
        let mut k = self.prefix.clone();
        k.push(1);
        key.serialize(&mut k).expect("near-flow: failed to serialize lock key");
        k
    }

    fn record(&self, storage_key: &[u8]) -> Option<LockRecord> {
        env::storage_read(storage_key).and_then(|b| LockRecord::try_from_slice(&b).ok())
    }

    /// Acquires `key` with no expiry.
    pub fn acquire(&mut self, key: &K) -> Result<Guard<LockGuard<K>>, Locked> {
        self.acquire_inner(key, None)
    }

    /// Acquires `key`; once `expires_after_ns` have passed, another
    /// transaction may take the lock over. This is a recovery backstop, not a
    /// substitute for releasing.
    pub fn acquire_with_expiry(
        &mut self,
        key: &K,
        expires_after_ns: u64,
    ) -> Result<Guard<LockGuard<K>>, Locked> {
        self.acquire_inner(key, Some(expires_after_ns))
    }

    fn acquire_inner(
        &mut self,
        key: &K,
        expires_after_ns: Option<u64>,
    ) -> Result<Guard<LockGuard<K>>, Locked> {
        let storage_key = self.storage_key(key);
        let now = env::block_timestamp();
        if let Some(rec) = self.record(&storage_key) {
            let expired = rec.expires_at.is_some_and(|t| now >= t);
            if !expired {
                return Err(Locked { acquired_at: rec.acquired_at, expires_at: rec.expires_at });
            }
        }
        let nonce_key = self.nonce_key();
        let nonce = env::storage_read(&nonce_key)
            .and_then(|b| u64::try_from_slice(&b).ok())
            .unwrap_or(0)
            .wrapping_add(1);
        env::storage_write(&nonce_key, &borsh::to_vec(&nonce).unwrap());
        let rec = LockRecord {
            nonce,
            acquired_at: now,
            expires_at: expires_after_ns.map(|d| now.saturating_add(d)),
        };
        env::storage_write(&storage_key, &borsh::to_vec(&rec).unwrap());
        Ok(Guard::new(LockGuard { storage_key, nonce, _key: PhantomData }))
    }

    /// Whether `key` is currently held (and not expired).
    pub fn is_locked(&self, key: &K) -> bool {
        let now = env::block_timestamp();
        self.record(&self.storage_key(key)).is_some_and(|rec| !rec.expires_at.is_some_and(|t| now >= t))
    }

    /// Removes a lock regardless of its holder: an administrative recovery
    /// path. A stale guard for it becomes a no-op on release.
    pub fn force_release(&mut self, key: &K) {
        env::storage_remove(&self.storage_key(key));
    }
}

impl<K> LockGuard<K> {
    fn release_now(self) {
        let current = env::storage_read(&self.storage_key).and_then(|b| LockRecord::try_from_slice(&b).ok());
        // Only release our own acquisition; after an expiry the lock may have
        // been taken over by someone else.
        if current.is_some_and(|rec| rec.nonce == self.nonce) {
            env::storage_remove(&self.storage_key);
        }
    }
}

impl<K: 'static> Guard<LockGuard<K>> {
    /// Releases the lock now, before the flow ends.
    pub fn release(self) {
        self.commit().release_now();
    }
}

/// Releasing is the compensation of a lock, and it runs on every exit
/// (`ON_OK`). It needs no contract state.
impl<K: 'static> Compensate for LockGuard<K> {
    type Contract = ();
    const ON_OK: bool = true;

    fn compensate(self, _contract: &mut ()) {
        self.release_now();
    }
}
