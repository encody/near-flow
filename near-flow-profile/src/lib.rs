//! Gas profiling for near-flow.
//!
//! * [`Lockfile`]: the `flow-gas.lock` format. `#[near_flow::flows]` reads it
//!   at compile time; `cargo near-flow profile` writes it.
//! * [`record`] (feature `sandbox`): called by sandbox tests on each
//!   transaction result, it turns the receipts of contracts built with
//!   near-flow's `profile` feature into [`Observation`]s.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use serde::{Deserialize, Serialize};

/// The lockfile's name, beside the contract crate's `Cargo.toml`.
pub const FILE_NAME: &str = "flow-gas.lock";

/// Lockfile format version.
pub const VERSION: u32 = 1;

/// Added to the worst observed usage to get a bound, in percent.
pub const DEFAULT_MARGIN_PERCENT: u64 = 20;

/// Environment variable naming the file that [`record`] appends
/// observations to. `cargo near-flow profile` sets it; when it is unset,
/// [`record`] does nothing.
pub const OUT_ENV: &str = "NEAR_FLOW_PROFILE";

/// The Cargo feature (on near-flow) that contracts must be built with while
/// profiling. It implies `trace`, so bounds hold for traced deployments.
pub const CONTRACT_FEATURE: &str = "near-flow/profile";

/// Prefix of the tag line near-flow's `profile` feature writes in every
/// generated receipt.
pub const TAG_PREFIX: &str = "near-flow-profile: ";

/// Whether this process runs under `cargo near-flow profile`.
pub fn profiling() -> bool {
    std::env::var_os(OUT_ENV).is_some()
}

/// Per-step gas bounds of one contract crate, in gas units.
#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq, Eq)]
pub struct Lockfile {
    pub version: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub flows: BTreeMap<String, FlowGas>,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq, Eq)]
pub struct FlowGas {
    /// The entry receipt (step 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<u64>,
    /// Keyed by step number.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub steps: BTreeMap<String, StepGas>,
}

/// Bounds for the receipts around one resume step.
#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq, Eq)]
pub struct StepGas {
    /// The resume receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<u64>,
    /// The finalizer after the resume receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finalize: Option<u64>,
    /// The awaited calls this step resumes from, in order: each call's
    /// receipt and every receipt it causes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calls: Vec<u64>,
    /// A call this step forwards to, with every receipt it causes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forward: Option<u64>,
}

#[derive(Debug)]
pub struct ParseError(String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ParseError {}

const HEADER: &str =
    "# Per-step gas bounds (gas units) for near-flow, written by `cargo near-flow profile`:\n\
# the worst usage observed in sandbox tests plus a margin. Regenerate it rather than editing it.\n\n";

impl Lockfile {
    pub fn new() -> Self {
        Lockfile { version: VERSION, flows: BTreeMap::new() }
    }

    pub fn parse(text: &str) -> Result<Self, ParseError> {
        let lock: Lockfile = toml::from_str(text).map_err(|e| ParseError(e.to_string()))?;
        if lock.version != VERSION {
            return Err(ParseError(format!(
                "unsupported {FILE_NAME} version {} (expected {VERSION})",
                lock.version
            )));
        }
        Ok(lock)
    }

    pub fn render(&self) -> String {
        let body = toml::to_string(self).expect("near-flow-profile: lockfile serializes");
        format!("{HEADER}{body}")
    }

    pub fn step(&self, flow: &str, step: u16) -> Option<&StepGas> {
        self.flows.get(flow)?.steps.get(&step.to_string())
    }

    /// Replaces the bounds of every measured item with the worst
    /// observation plus `margin_percent`. Items not observed keep their
    /// bounds.
    pub fn apply(&mut self, observations: &[Observation], margin_percent: u64) {
        for (key, gas) in worst(observations) {
            let bound = with_margin(gas, margin_percent);
            let flow = self.flows.entry(key.flow.clone()).or_default();
            if key.measured == Measured::Entry {
                flow.entry = Some(bound);
                continue;
            }
            let step = flow.steps.entry(key.step.to_string()).or_default();
            match key.measured {
                Measured::Entry => {}
                Measured::Resume => step.resume = Some(bound),
                Measured::Finalize => step.finalize = Some(bound),
                Measured::Forward => step.forward = Some(bound),
                Measured::Call { index } => {
                    if step.calls.len() <= index {
                        step.calls.resize(index + 1, 0);
                    }
                    step.calls[index] = bound;
                }
            }
        }
    }

    /// Observations above their locked bound, or with no bound at all.
    pub fn violations(&self, observations: &[Observation]) -> Vec<String> {
        let mut out = Vec::new();
        for (key, gas) in worst(observations) {
            let step = self.step(&key.flow, key.step);
            let bound = match key.measured {
                Measured::Entry => self.flows.get(&key.flow).and_then(|f| f.entry),
                Measured::Resume => step.and_then(|s| s.resume),
                Measured::Finalize => step.and_then(|s| s.finalize),
                Measured::Forward => step.and_then(|s| s.forward),
                Measured::Call { index } => step.and_then(|s| s.calls.get(index).copied()),
            };
            match bound {
                Some(b) if gas <= b => {}
                Some(b) => out.push(format!("{key}: used {gas} gas, over its bound of {b}")),
                None => out.push(format!("{key}: used {gas} gas, and {FILE_NAME} has no bound for it")),
            }
        }
        out
    }
}

fn with_margin(gas: u64, margin_percent: u64) -> u64 {
    let scaled = u128::from(gas) * u128::from(100 + margin_percent);
    u64::try_from(scaled.div_ceil(100)).unwrap_or(u64::MAX)
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Key {
    flow: String,
    step: u16,
    measured: Measured,
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.measured {
            Measured::Entry => write!(f, "flow `{}` entry", self.flow),
            Measured::Resume => write!(f, "flow `{}` step {} resume", self.flow, self.step),
            Measured::Finalize => write!(f, "flow `{}` step {} finalizer", self.flow, self.step),
            Measured::Forward => write!(f, "flow `{}` step {} forwarded call", self.flow, self.step),
            Measured::Call { index } => write!(f, "flow `{}` step {} call {index}", self.flow, self.step),
        }
    }
}

fn worst(observations: &[Observation]) -> BTreeMap<Key, u64> {
    let mut out: BTreeMap<Key, u64> = BTreeMap::new();
    for o in observations {
        let key = Key { flow: o.flow.clone(), step: o.step, measured: o.measured };
        let slot = out.entry(key).or_default();
        *slot = (*slot).max(o.gas);
    }
    out
}

/// Gas measured for one receipt (or, for calls, one receipt and its
/// descendants) of a profiled contract.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    /// The contract crate's package name.
    pub package: String,
    pub flow: String,
    pub step: u16,
    pub measured: Measured,
    pub gas: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Measured {
    Entry,
    Resume,
    Finalize,
    Call { index: usize },
    Forward,
}

/// What a generated receipt's tag line says it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    pub package: String,
    pub flow: String,
    pub kind: TagKind,
    pub step: u16,
    /// For a resume receipt: how many awaited results it reads.
    pub calls: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagKind {
    Entry,
    Resume,
    Finalize,
    Wrap,
}

impl Tag {
    /// Parses `near-flow-profile: <package> <flow> <kind> <step> <calls>`.
    pub fn parse(line: &str) -> Option<Tag> {
        let mut parts = line.strip_prefix(TAG_PREFIX)?.split(' ');
        let package = parts.next()?.to_owned();
        let flow = parts.next()?.to_owned();
        let kind = match parts.next()? {
            "entry" => TagKind::Entry,
            "resume" => TagKind::Resume,
            "finalize" => TagKind::Finalize,
            "wrap" => TagKind::Wrap,
            _ => return None,
        };
        let step = parts.next()?.parse().ok()?;
        let calls = parts.next()?.parse().ok()?;
        Some(Tag { package, flow, kind, step, calls })
    }
}

/// One receipt's execution outcome, as far as profiling needs it.
#[derive(Clone, Debug)]
pub struct Receipt {
    pub id: [u8; 32],
    pub logs: Vec<String>,
    /// Receipts this one created, in creation order.
    pub children: Vec<[u8; 32]>,
    pub gas_burnt: u64,
}

/// Measures every generated receipt among one transaction's receipts.
pub fn observe(receipts: &[Receipt]) -> Vec<Observation> {
    let by_id: HashMap<[u8; 32], &Receipt> = receipts.iter().map(|r| (r.id, r)).collect();
    let tag_of = |r: &Receipt| r.logs.iter().find_map(|l| Tag::parse(l));
    let subtree = |id: &[u8; 32]| -> u64 {
        let mut total = 0u64;
        let mut stack = vec![*id];
        while let Some(id) = stack.pop() {
            if let Some(r) = by_id.get(&id) {
                total = total.saturating_add(r.gas_burnt);
                stack.extend(r.children.iter().copied());
            }
        }
        total
    };

    let mut out = Vec::new();
    for r in receipts {
        let Some(tag) = tag_of(r) else { continue };
        let observation = |step: u16, measured: Measured, gas: u64| Observation {
            package: tag.package.clone(),
            flow: tag.flow.clone(),
            step,
            measured,
            gas,
        };
        match tag.kind {
            TagKind::Entry => out.push(observation(0, Measured::Entry, r.gas_burnt)),
            TagKind::Resume => out.push(observation(tag.step, Measured::Resume, r.gas_burnt)),
            TagKind::Finalize => out.push(observation(tag.step, Measured::Finalize, r.gas_burnt)),
            TagKind::Wrap => continue,
        }
        if tag.kind == TagKind::Finalize {
            continue;
        }
        // A step schedules its awaited calls, then their resume receipt; a
        // forwarded call, then `__flow_wrap`.
        for (i, child) in r.children.iter().enumerate() {
            let Some(child_tag) = by_id.get(child).and_then(|c| tag_of(c)) else { continue };
            match child_tag.kind {
                TagKind::Resume if child_tag.flow == tag.flow && i >= child_tag.calls => {
                    for (index, call) in r.children[i - child_tag.calls..i].iter().enumerate() {
                        out.push(observation(child_tag.step, Measured::Call { index }, subtree(call)));
                    }
                }
                TagKind::Wrap if i >= 1 => {
                    out.push(observation(tag.step, Measured::Forward, subtree(&r.children[i - 1])));
                }
                _ => {}
            }
        }
    }
    out
}

/// Appends the observations of one transaction to the file named by
/// [`OUT_ENV`]. Does nothing when not profiling.
#[cfg(feature = "sandbox")]
pub fn record(result: &near_workspaces::result::ExecutionFinalResult) {
    let Some(path) = std::env::var_os(OUT_ENV) else { return };
    let receipts: Vec<Receipt> = result
        .receipt_outcomes()
        .iter()
        .map(|o| Receipt {
            id: o.transaction_hash.0,
            logs: o.logs.clone(),
            children: o.receipt_ids.iter().map(|h| h.0).collect(),
            gas_burnt: o.gas_burnt.as_gas(),
        })
        .collect();
    append(std::path::Path::new(&path), &observe(&receipts))
        .expect("near-flow-profile: writing observations");
}

/// Appends observations to a JSON-lines file.
pub fn append(path: &std::path::Path, observations: &[Observation]) -> std::io::Result<()> {
    use std::io::Write;
    let mut text = String::new();
    for o in observations {
        text.push_str(&serde_json::to_string(o).expect("observation serializes"));
        text.push('\n');
    }
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(text.as_bytes())
}

/// Reads a JSON-lines file written by [`append`].
pub fn read(path: &std::path::Path) -> std::io::Result<Vec<Observation>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(id: u8, log: Option<&str>, children: &[u8], gas: u64) -> Receipt {
        Receipt {
            id: [id; 32],
            logs: log.map(|l| vec![l.to_owned()]).unwrap_or_default(),
            children: children.iter().map(|&c| [c; 32]).collect(),
            gas_burnt: gas,
        }
    }

    fn obs(flow: &str, step: u16, measured: Measured, gas: u64) -> Observation {
        Observation { package: "pkg".into(), flow: flow.into(), step, measured, gas }
    }

    #[test]
    fn observes_steps_calls_and_forwards() {
        // entry(1) -> [detached(2), call a(3) -> callee child(4), call b(5), resume(6), finalize(7)]
        // resume(6) -> [forwarded(8), wrap(9)]
        let receipts = vec![
            receipt(1, Some("near-flow-profile: pkg f entry 0 0"), &[2, 3, 5, 6, 7], 10),
            receipt(2, None, &[], 1000),
            receipt(3, None, &[4], 20),
            receipt(4, None, &[], 5),
            receipt(5, None, &[], 30),
            receipt(6, Some("near-flow-profile: pkg f resume 1 2"), &[8, 9], 40),
            receipt(7, Some("near-flow-profile: pkg f finalize 1 0"), &[], 50),
            receipt(8, None, &[], 60),
            receipt(9, Some("near-flow-profile: - - wrap 0 0"), &[], 3),
        ];
        let mut got = observe(&receipts);
        got.sort_by_key(|o| (o.step, o.measured));
        assert_eq!(
            got,
            vec![
                obs("f", 0, Measured::Entry, 10),
                obs("f", 1, Measured::Resume, 40),
                obs("f", 1, Measured::Finalize, 50),
                obs("f", 1, Measured::Call { index: 0 }, 25),
                obs("f", 1, Measured::Call { index: 1 }, 30),
                obs("f", 1, Measured::Forward, 60),
            ]
        );
    }

    #[test]
    fn apply_takes_the_worst_plus_margin_and_round_trips() {
        let mut lock = Lockfile::new();
        lock.apply(
            &[
                obs("f", 0, Measured::Entry, 100),
                obs("f", 0, Measured::Entry, 200),
                obs("f", 1, Measured::Call { index: 1 }, 10),
                obs("f", 1, Measured::Resume, 7),
            ],
            20,
        );
        assert_eq!(lock.flows["f"].entry, Some(240));
        let step = lock.step("f", 1).unwrap();
        assert_eq!(step.calls, vec![0, 12]);
        assert_eq!(step.resume, Some(9));
        assert_eq!(Lockfile::parse(&lock.render()).unwrap(), lock);
    }

    #[test]
    fn violations_report_overruns_and_missing_bounds() {
        let mut lock = Lockfile::new();
        lock.apply(&[obs("f", 1, Measured::Resume, 100)], 0);
        let v = lock.violations(&[obs("f", 1, Measured::Resume, 101), obs("f", 1, Measured::Finalize, 1)]);
        assert_eq!(v.len(), 2, "{v:?}");
        assert!(v[0].contains("over its bound of 100"), "{}", v[0]);
        assert!(v[1].contains("no bound"), "{}", v[1]);
        assert!(lock.violations(&[obs("f", 1, Measured::Resume, 100)]).is_empty());
    }

    #[test]
    fn rejects_other_versions() {
        assert!(Lockfile::parse("version = 2\n").is_err());
        assert!(Lockfile::parse("version = 1\n").is_ok());
    }
}
