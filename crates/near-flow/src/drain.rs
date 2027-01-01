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
//! ```
//! # use near_sdk::{near, PanicOnDefault};
//! # #[near(contract_state)]
//! # #[derive(PanicOnDefault)]
//! # pub struct Contract {}
//! # #[near]
//! # impl Contract {
//! /// Upgrade, step 3: deployed in one transaction with the new code.
//! #[private]
//! pub fn migrate() {
//!     near_flow::drain::assert_drained();
//!     // ... migrate the contract's own state here, if it changed ...
//!     near_flow::drain::stop();
//! }
//! # }
//! # fn main() {}
//! ```
//!
//! Step 3 is what makes an upgrade safe. A NEAR transaction's actions succeed
//! or fail together, so when [`assert_drained`] panics the deploy is undone
//! and the old code stays. Without it, nothing stops a deploy while flows are
//! in flight: their continuations are then refused when only the flow's own
//! code changed, but a change outside the flow, such as to a type it carries
//! across an `.await`, is only caught if the contract bumps
//! `#[flow(schema_version = N)]` ([ADR 0005](https://github.com/encody/near-flow/blob/main/docs/adr/0005-flow-compatibility-is-declared.md)).
//!
//! ## Stuck flows
//!
//! Every step of a flow is followed by a finalizer that ends the flow's record
//! when the flow ends, so a flow that makes no progress for
//! `stale_after_blocks` means a receipt near-flow scheduled never ran. That is
//! almost always a bug, in near-flow or in the contract (hand-edited gas
//! bounds, say); extreme network congestion is the rare exception. Such a
//! flow no longer holds up [`is_complete`].
//! [`stuck`] lists these flows and [`abandon`] ends one for good. Investigate
//! the cause first: abandoning is recovery, not a routine step.

use borsh::{BorshDeserialize, BorshSerialize};
use near_sdk::env;

/// More than the longest legitimate wait between two steps: yield waits up
/// to 200 blocks.
pub const DEFAULT_STALE_AFTER_BLOCKS: u64 = 500;

const DRAINING_KEY: &[u8] = b"__nf:draining";
/// The id of the most recently recorded flow in flight: the head of a
/// doubly linked list through the records, so recording and ending a flow
/// touch a fixed number of entries however many flows are in flight, and
/// cost the gas profiling measured. It exists exactly while a flow is in
/// flight, which every version of near-flow checks the same way.
const FIRST_KEY: &[u8] = b"__nf:in_flight";
const RECORD_PREFIX: &[u8] = b"__nf:flow:";

/// A flow that is waiting for a call.
#[near_sdk::near(serializers = [json])]
#[derive(BorshSerialize, BorshDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct InFlight {
    /// The flow's id.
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
    // The list's head is removed when its last flow ends.
    if env::storage_has_key(FIRST_KEY) {
        let flows: Vec<String> = in_flight()
            .iter()
            .map(|r| format!("{} (`{}`, last step at block {})", r.id, r.flow, r.last_step_height))
            .collect();
        let listed =
            if flows.is_empty() { "records this code can't read".to_owned() } else { flows.join(", ") };
        env::panic_str(&format!("near-flow: not upgrading: flows are still in flight: {listed}"));
    }
}

/// Every flow recorded as in flight, stuck ones included: the list up to
/// its first record this code can't read.
pub fn in_flight() -> Vec<InFlight> {
    let mut flows = Vec::new();
    let mut next = read_first();
    while let Some(e) = (next != 0).then(|| read_entry(next)).flatten() {
        next = e.next;
        flows.push(e.record);
    }
    flows
}

/// Flows with no progress within `stale_after_blocks`. Almost always a bug;
/// see the module docs.
pub fn stuck(stale_after_blocks: u64) -> Vec<InFlight> {
    in_flight().into_iter().filter(|r| r.is_stuck(stale_after_blocks)).collect()
}

/// Ends a stuck flow for good: removes its record.
/// A receipt of it that arrives later fails instead of continuing it.
/// Refuses a flow that made progress within `stale_after_blocks`.
pub fn abandon(flow_id: u64, stale_after_blocks: u64) -> Result<InFlight, AbandonError> {
    let record = read_entry(flow_id).ok_or(AbandonError::NotFound)?.record;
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

/// A flow's record as stored: with its neighbours in the list (0: none).
#[doc(hidden)]
#[derive(BorshSerialize, BorshDeserialize)]
pub struct Entry {
    pub record: InFlight,
    pub prev: u64,
    pub next: u64,
}

fn record_key(id: u64) -> Vec<u8> {
    [RECORD_PREFIX, &id.to_le_bytes()].concat()
}

fn read_entry(id: u64) -> Option<Entry> {
    env::storage_read(&record_key(id)).and_then(|b| Entry::try_from_slice(&b).ok())
}

fn write_entry(e: &Entry) {
    env::storage_write(&record_key(e.record.id), &borsh::to_vec(e).unwrap());
}

fn read_first() -> u64 {
    env::storage_read(FIRST_KEY).and_then(|b| u64::try_from_slice(&b).ok()).unwrap_or(0)
}

/// Points `id`'s `prev` (else `next`) link at `to`.
fn relink(id: u64, to: u64, prev: bool) {
    if let Some(mut e) = read_entry(id) {
        *(if prev { &mut e.prev } else { &mut e.next }) = to;
        write_entry(&e);
    }
}

/// Records that flow `id` took a step now and is waiting for a call.
pub(crate) fn record_step(id: u64, flow: &str) {
    let record = InFlight { id, flow: flow.to_owned(), last_step_height: env::block_height() };
    let entry = match read_entry(id) {
        Some(e) => Entry { record, ..e },
        None => {
            let first = read_first();
            if first != 0 {
                relink(first, id, true);
            }
            env::storage_write(FIRST_KEY, &borsh::to_vec(&id).unwrap());
            Entry { record, prev: 0, next: first }
        }
    };
    write_entry(&entry);
}

/// Whether flow `id` is still recorded, i.e. hasn't ended or been abandoned.
pub(crate) fn is_recorded(id: u64) -> bool {
    env::storage_has_key(&record_key(id))
}

/// The flow ended (or was abandoned): drop its record.
pub(crate) fn end_flow(id: u64) {
    if id == 0 {
        return;
    }
    let entry = read_entry(id);
    env::storage_remove(&record_key(id));
    if let Some(e) = entry {
        if e.prev == 0 {
            if e.next == 0 {
                env::storage_remove(FIRST_KEY);
            } else {
                env::storage_write(FIRST_KEY, &borsh::to_vec(&e.next).unwrap());
            }
        } else {
            relink(e.prev, e.next, false);
        }
        if e.next != 0 {
            relink(e.next, e.prev, true);
        }
    }
}
