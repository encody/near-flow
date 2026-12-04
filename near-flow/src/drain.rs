//! Draining flows before an upgrade.
//!
//! A NEAR account runs one version of its code at a time, and a flow's
//! continuation only resumes the exact code that created it. So upgrade a
//! contract with flows like this:
//!
//! 1. [`start`]: new flows are rejected from now on (methods that aren't flows
//!    are unaffected);
//! 2. poll [`is_complete`] until it is true (normally a few seconds);
//! 3. deploy the new code in one transaction with a call to a migration
//!    method in it that calls [`assert_drained`] and then [`stop`], so flows
//!    may start again as soon as the new code is live.
//!
//! near-flow doesn't decide who may do this: expose these functions in the
//! contract's own admin methods. [`stop`] on its own is for calling off an
//! upgrade.
//!
//! ```ignore
//! /// Upgrade, step 3: deployed in one transaction with the new code.
//! #[private]
//! pub fn migrate() {
//!     near_flow::drain::assert_drained();
//!     // ... migrate the contract's own state here, if it changed ...
//!     near_flow::drain::stop();
//! }
//! ```
//!
//! Step 3 is what makes an upgrade safe. A NEAR transaction's actions succeed
//! or fail together, so when [`assert_drained`] panics the deploy is undone
//! and the old code stays. Without it, nothing stops a deploy while flows are
//! in flight: their continuations are then refused when only the flow's own
//! code changed, but a change outside the flow, such as to a type it carries
//! across an `.await`, is only caught if the contract bumps
//! `#[flows(schema_version = N)]` (ADR 0005).
//!
//! ## Stuck flows
//!
//! Every step of a flow is followed by a finalizer that ends the flow's record
//! when the flow ends, so a flow that makes no progress for
//! `stale_after_blocks` means a receipt near-flow scheduled never ran. That is
//! almost always a bug, in near-flow or in the contract (hand-edited gas
//! bounds, say); extreme network congestion is the rare exception. Such a
//! flow no longer holds up [`is_complete`], but it may still hold locks.
//! [`stuck`] lists these flows and [`abandon`] ends one for good. Investigate
//! the cause first: abandoning is recovery, not a routine step.

use borsh::{BorshDeserialize, BorshSerialize};
use near_sdk::env;

/// More than the longest legitimate wait between two steps: yield waits up
/// to 200 blocks.
pub const DEFAULT_STALE_AFTER_BLOCKS: u64 = 500;

const DRAINING_KEY: &[u8] = b"__nf:draining";
const INDEX_KEY: &[u8] = b"__nf:in_flight";
const RECORD_PREFIX: &[u8] = b"__nf:flow:";

/// A flow that is waiting for a call.
#[derive(
    BorshSerialize, BorshDeserialize, serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq,
)]
pub struct InFlight {
    pub id: u64,
    /// The flow's method name.
    pub flow: String,
    /// The block height of its latest step.
    pub last_step_height: u64,
}

impl InFlight {
    fn is_stuck(&self, stale_after_blocks: u64) -> bool {
        self.last_step_height.saturating_add(stale_after_blocks) <= env::block_height()
    }
}

/// Why [`abandon`] refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AbandonError {
    /// No flow with this id is in flight.
    NotFound,
    /// The flow made progress within `stale_after_blocks`.
    StillProgressing(InFlight),
}

impl std::fmt::Display for AbandonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AbandonError::NotFound => f.write_str("no such flow in flight"),
            AbandonError::StillProgressing(r) => {
                write!(f, "flow {} (`{}`) made progress at block {}", r.id, r.flow, r.last_step_height)
            }
        }
    }
}

impl std::error::Error for AbandonError {}

/// Rejects new flows from now on. Flows already in flight continue.
pub fn start() {
    env::storage_write(DRAINING_KEY, &[1]);
}

/// Lets flows start again.
pub fn stop() {
    env::storage_remove(DRAINING_KEY);
}

/// Whether a drain is in progress.
pub fn is_draining() -> bool {
    env::storage_has_key(DRAINING_KEY)
}

/// Whether no flow has made progress within `stale_after_blocks`
/// ([`DEFAULT_STALE_AFTER_BLOCKS`] unless the contract knows better).
pub fn is_complete(stale_after_blocks: u64) -> bool {
    in_flight().iter().all(|r| r.is_stuck(stale_after_blocks))
}

/// Panics unless a drain is in progress and no flow is in flight, stuck ones
/// included ([`abandon`] those first). Call it from the migration method
/// that is deployed in the same transaction as the new code, so a deploy
/// that didn't drain is undone (see the module docs).
///
/// It runs in the new code, on records the old code wrote, so it doesn't
/// trust decoding them: any record of a flow in flight refuses the upgrade,
/// even one this code can't read.
pub fn assert_drained() {
    if !is_draining() {
        env::panic_str("near-flow: not upgrading: no drain is in progress (call `drain::start()` first)");
    }
    // The index is removed when its last flow ends.
    if env::storage_has_key(INDEX_KEY) {
        let flows: Vec<String> = in_flight()
            .iter()
            .map(|r| format!("{} (`{}`, last step at block {})", r.id, r.flow, r.last_step_height))
            .collect();
        let listed =
            if flows.is_empty() { "records this code can't read".to_owned() } else { flows.join(", ") };
        env::panic_str(&format!("near-flow: not upgrading: flows are still in flight: {listed}"));
    }
}

/// Every flow recorded as in flight, stuck ones included.
pub fn in_flight() -> Vec<InFlight> {
    read_index().into_iter().filter_map(read_record).collect()
}

/// Flows with no progress within `stale_after_blocks`. Almost always a bug;
/// see the module docs.
pub fn stuck(stale_after_blocks: u64) -> Vec<InFlight> {
    in_flight().into_iter().filter(|r| r.is_stuck(stale_after_blocks)).collect()
}

/// Ends a stuck flow for good: removes its record and releases its locks.
/// A receipt of it that arrives later fails instead of continuing it.
/// Refuses a flow that made progress within `stale_after_blocks`.
pub fn abandon(flow_id: u64, stale_after_blocks: u64) -> Result<InFlight, AbandonError> {
    let record = read_record(flow_id).ok_or(AbandonError::NotFound)?;
    if !record.is_stuck(stale_after_blocks) {
        return Err(AbandonError::StillProgressing(record));
    }
    end_flow(flow_id);
    env::log_str(&format!(
        "near-flow: abandoned flow {} (`{}`), stuck since block {}",
        record.id, record.flow, record.last_step_height
    ));
    Ok(record)
}

fn record_key(id: u64) -> Vec<u8> {
    [RECORD_PREFIX, &id.to_le_bytes()].concat()
}

fn read_record(id: u64) -> Option<InFlight> {
    env::storage_read(&record_key(id)).and_then(|b| InFlight::try_from_slice(&b).ok())
}

fn read_index() -> Vec<u64> {
    env::storage_read(INDEX_KEY).and_then(|b| Vec::<u64>::try_from_slice(&b).ok()).unwrap_or_default()
}

fn write_index(index: &[u64]) {
    if index.is_empty() {
        env::storage_remove(INDEX_KEY);
    } else {
        env::storage_write(INDEX_KEY, &borsh::to_vec(index).unwrap());
    }
}

/// Records that flow `id` took a step now and is waiting for a call.
pub(crate) fn record_step(id: u64, flow: &str) {
    let key = record_key(id);
    if !env::storage_has_key(&key) {
        let mut index = read_index();
        index.push(id);
        write_index(&index);
    }
    let record = InFlight { id, flow: flow.to_owned(), last_step_height: env::block_height() };
    env::storage_write(&key, &borsh::to_vec(&record).unwrap());
}

/// Whether flow `id` is still recorded, i.e. hasn't ended or been abandoned.
pub(crate) fn is_recorded(id: u64) -> bool {
    env::storage_has_key(&record_key(id))
}

/// The flow ended (or was abandoned): drop its record and release its locks.
pub(crate) fn end_flow(id: u64) {
    if id == 0 {
        return;
    }
    if env::storage_remove(&record_key(id)) {
        let mut index = read_index();
        index.retain(|&i| i != id);
        write_index(&index);
    }
    crate::locks::release_flow(id);
}
