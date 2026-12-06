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
pub const VERSION: u32 = 2;

/// Added to the worst observed usage to get a bound, in percent.
pub const DEFAULT_MARGIN_PERCENT: u64 = 20;

/// The least margin added to any bound, in gas: 1 Tgas.
pub const DEFAULT_MARGIN_FLOOR: u64 = 1_000_000_000_000;

/// What a bound adds to the worst observation: `percent` of it, but at least
/// `floor` gas, so small receipts get real slack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Margin {
    pub percent: u64,
    pub floor: u64,
}

impl Margin {
    pub fn bound(&self, gas: u64) -> u64 {
        let scaled = (u128::from(gas) * u128::from(self.percent)).div_ceil(100);
        let extra = u64::try_from(scaled).unwrap_or(u64::MAX).max(self.floor);
        gas.saturating_add(extra)
    }
}

/// Environment variable naming the file that [`record`] appends
/// observations to. `cargo near-flow profile` sets it; when it is unset,
/// [`record`] does nothing.
pub const OUT_ENV: &str = "NEAR_FLOW_PROFILE";

/// The Cargo feature (on near-flow) that contracts must be built with while
/// profiling. It implies `trace`, so bounds hold for traced deployments.
pub const CONTRACT_FEATURE: &str = "near-flow/profile";

/// Prefix of the tag lines near-flow's `profile` feature writes in every
/// generated receipt.
pub const TAG_PREFIX: &str = "near-flow-profile: ";

/// Whether this process runs under `cargo near-flow profile`.
pub fn profiling() -> bool {
    std::env::var_os(OUT_ENV).is_some()
}

/// A step's layout hash as the lockfile and tag lines spell it.
pub fn layout_hex(layout: u64) -> String {
    format!("{layout:016x}")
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
    /// Keyed by step number; step 0 is the entry receipt.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub steps: BTreeMap<String, StepGas>,
}

/// Bounds for one step's receipt and the receipts around it.
#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq, Eq)]
pub struct StepGas {
    /// Hash of the step's code when it was measured. The macro ignores the
    /// bounds when it no longer matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<String>,
    /// The step's own receipt: the entry for step 0, else its resume receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<u64>,
    /// The finalizer after the resume receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finalize: Option<u64>,
    /// The awaited calls this step resumes from, in order: each call's
    /// receipt and every receipt it causes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calls: Vec<u64>,
    /// Indices into `calls` of calls built with near-sdk's builder
    /// (`.returns::<R>()` and friends), whose static gas near-flow can't set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prebuilt: Vec<usize>,
    /// Calls this step's receipt detaches, in order, with every receipt each
    /// one causes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detached: Vec<u64>,
    /// A call this step's receipt forwards to, with every receipt it causes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forward: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forward_prebuilt: bool,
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
                "unsupported {FILE_NAME} version {} (expected {VERSION}); regenerate it with `cargo near-flow profile`",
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
    /// observation plus `margin`, raised to the largest gas setting observed
    /// for it, or exactly its override. Items not observed keep their
    /// bounds, unless their step's layout changed: then the step's old bounds
    /// are dropped.
    pub fn apply(&mut self, observations: &[Observation], margin: Margin) {
        self.update(observations, margin, false);
    }

    /// As [`Lockfile::apply`], but a bound only ever rises: for observations
    /// from tests that failed, which may have stopped before an item's worst
    /// path. A step whose layout changed still loses its old bounds, which
    /// were for other code.
    pub fn raise(&mut self, observations: &[Observation], margin: Margin) {
        self.update(observations, margin, true);
    }

    fn update(&mut self, observations: &[Observation], margin: Margin, raise_only: bool) {
        for o in observations {
            let Some(layout) = &o.layout else { continue };
            let step =
                self.flows.entry(o.flow.clone()).or_default().steps.entry(o.step.to_string()).or_default();
            if step.layout.as_ref() != Some(layout) {
                *step = StepGas { layout: Some(layout.clone()), ..Default::default() };
            }
        }
        for (key, worst) in worst(observations) {
            let new = worst.bound(margin);
            let bound = |old: Option<u64>| if raise_only { old.unwrap_or(0).max(new) } else { new };
            let step = self
                .flows
                .entry(key.flow.clone())
                .or_default()
                .steps
                .entry(key.step.to_string())
                .or_default();
            match key.measured {
                Measured::Receipt => step.receipt = Some(bound(step.receipt)),
                Measured::Finalize => step.finalize = Some(bound(step.finalize)),
                Measured::Forward => {
                    step.forward = Some(bound(step.forward));
                    step.forward_prebuilt = worst.prebuilt;
                }
                Measured::Call { index } => {
                    {
                        let b = bound(step.calls.get(index).copied());
                        set_index(&mut step.calls, index, b)
                    };
                    step.prebuilt.retain(|&i| i != index);
                    if worst.prebuilt {
                        step.prebuilt.push(index);
                        step.prebuilt.sort_unstable();
                    }
                }
                Measured::Detached { index } => {
                    let b = bound(step.detached.get(index).copied());
                    set_index(&mut step.detached, index, b)
                }
            }
        }
    }

    /// Observations above their locked bound, or with no bound at all.
    pub fn violations(&self, observations: &[Observation]) -> Vec<String> {
        let mut out = Vec::new();
        for (key, worst) in worst(observations) {
            let step = self.step(&key.flow, key.step);
            let bound = match key.measured {
                Measured::Receipt => step.and_then(|s| s.receipt),
                Measured::Finalize => step.and_then(|s| s.finalize),
                Measured::Forward => step.and_then(|s| s.forward),
                Measured::Call { index } => step.and_then(|s| s.calls.get(index).copied()),
                Measured::Detached { index } => step.and_then(|s| s.detached.get(index).copied()),
            };
            let gas = worst.gas;
            match (bound, worst.setting) {
                (None, _) => out.push(format!("{key}: used {gas} gas, and {FILE_NAME} has no bound for it")),
                (Some(b), _) if gas > b => out.push(format!("{key}: used {gas} gas, over its bound of {b}")),
                // A run would panic asking for more than its plan, or a
                // changed override would be reserved at its old value.
                (Some(b), Some(h)) if h > b || (worst.overridden && h != b) => {
                    let what = if worst.overridden { "gas override" } else { "gas setting" };
                    out.push(format!("{key}: {what} of {h} gas, but its bound is {b}"))
                }
                _ => {}
            }
        }
        out
    }
}

/// Gas settings below the gas actually used: a hint there has no effect, and
/// an override leaves the item short of what it used.
pub fn weak_settings(observations: &[Observation]) -> Vec<String> {
    worst(observations)
        .into_iter()
        .filter_map(|(key, worst)| {
            let hint = worst.setting?;
            (hint < worst.gas).then(|| {
                if worst.overridden {
                    format!("{key}: gas override of {hint} is below the {} gas it used", worst.gas)
                } else if worst.any_overridden {
                    format!(
                        "{key}: gas override of {hint}, on some runs, is below the {} gas a run used",
                        worst.gas
                    )
                } else {
                    format!(
                        "{key}: gas hint of {hint} is below the {} gas it used, so it has no effect",
                        worst.gas
                    )
                }
            })
        })
        .collect()
}

fn set_index(v: &mut Vec<u64>, index: usize, value: u64) {
    if v.len() <= index {
        v.resize(index + 1, 0);
    }
    v[index] = value;
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Key {
    flow: String,
    step: u16,
    measured: Measured,
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (flow, step) = (&self.flow, self.step);
        match self.measured {
            Measured::Receipt if step == 0 => write!(f, "flow `{flow}` entry"),
            Measured::Receipt => write!(f, "flow `{flow}` step {step} resume"),
            Measured::Finalize => write!(f, "flow `{flow}` step {step} finalizer"),
            Measured::Forward => write!(f, "flow `{flow}` step {step} forwarded call"),
            Measured::Call { index } => write!(f, "flow `{flow}` step {step} call {index}"),
            Measured::Detached { index } => write!(f, "flow `{flow}` step {step} detached call {index}"),
        }
    }
}

struct Worst {
    gas: u64,
    setting: Option<u64>,
    /// Every observation whose settings are known was an override. One that
    /// wasn't, a path where the override isn't written, keeps its usage in
    /// the bound.
    overridden: bool,
    /// Some observation was an override.
    any_overridden: bool,
    prebuilt: bool,
}

impl Worst {
    /// An override exactly, when every observation had one; otherwise the
    /// worst usage plus `margin`, at least the largest setting.
    fn bound(&self, margin: Margin) -> u64 {
        match self.setting {
            Some(h) if self.overridden => h,
            hint => margin.bound(self.gas).max(hint.unwrap_or(0)),
        }
    }
}

fn worst(observations: &[Observation]) -> BTreeMap<Key, Worst> {
    let mut out: BTreeMap<Key, Worst> = BTreeMap::new();
    for o in observations {
        let key = Key { flow: o.flow.clone(), step: o.step, measured: o.measured };
        let w = out.entry(key).or_insert(Worst {
            gas: 0,
            setting: None,
            overridden: true,
            any_overridden: false,
            prebuilt: false,
        });
        w.gas = w.gas.max(o.gas);
        w.setting = w.setting.max(o.setting);
        if !o.settings_unknown {
            w.overridden &= o.overridden;
        }
        w.any_overridden |= o.overridden;
        w.prebuilt |= o.prebuilt;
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
    /// The step's layout hash (on [`Measured::Receipt`] only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<String>,
    /// The gas its settings asked for, if any: a hint or an override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setting: Option<u64>,
    /// `setting` is an override: the bound is exactly it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub overridden: bool,
    /// A call built with near-sdk's builder.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prebuilt: bool,
    /// A receipt that panicked before logging what its settings asked for:
    /// it neither has nor lacks an override.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub settings_unknown: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Measured {
    Receipt,
    Finalize,
    Call { index: usize },
    Detached { index: usize },
    Forward,
}

/// One tag line: `near-flow-profile: <package> <flow> <kind> <step>
/// [<key>=<value>]...`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    pub package: String,
    pub flow: String,
    pub kind: TagKind,
    pub step: u16,
    fields: HashMap<String, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagKind {
    /// The entry receipt began: `layout`.
    Entry,
    /// A resume receipt began: `layout`.
    Resume,
    Finalize,
    /// What a step's receipt created, in order: `detached` calls, then either
    /// `calls` awaited calls (resuming into step `next`) or a `forward`ed
    /// call. Also `prebuilt` (indices into the calls), `forward_prebuilt`,
    /// what the receipt's own `gas_hint!`s or `gas_override!`s ask (`setting`,
    /// `overridden`), and per item what its settings ask, `call_settings`,
    /// `detached_settings`, `forward_setting` (0: nothing), and which are
    /// overrides, `call_overridden`, `detached_overridden` (indices), `forward_overridden`.
    Schedule,
    Wrap,
}

impl Tag {
    pub fn parse(line: &str) -> Option<Tag> {
        let mut parts = line.strip_prefix(TAG_PREFIX)?.split(' ');
        let package = parts.next()?.to_owned();
        let flow = parts.next()?.to_owned();
        let kind = match parts.next()? {
            "entry" => TagKind::Entry,
            "resume" => TagKind::Resume,
            "finalize" => TagKind::Finalize,
            "schedule" => TagKind::Schedule,
            "wrap" => TagKind::Wrap,
            _ => return None,
        };
        let step = parts.next()?.parse().ok()?;
        let fields =
            parts.filter_map(|p| p.split_once('=')).map(|(k, v)| (k.to_owned(), v.to_owned())).collect();
        Some(Tag { package, flow, kind, step, fields })
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.fields.get(key).map(String::as_str)
    }

    fn number(&self, key: &str) -> u64 {
        self.get(key).and_then(|v| v.parse().ok()).unwrap_or(0)
    }

    fn numbers(&self, key: &str) -> Vec<u64> {
        self.get(key).map(|v| v.split(',').filter_map(|n| n.parse().ok()).collect()).unwrap_or_default()
    }
}

fn setting(value: u64) -> Option<u64> {
    (value != 0).then_some(value)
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
/// Pairs each entry or resume tag with the schedule tag its step ends with,
/// by index into `tags`. A flow entered from another flow's step runs inside
/// it, so its tags nest: a schedule tag ends the innermost open step of the
/// same flow and step, even one entered twice.
fn schedule_tags(tags: &[Tag]) -> HashMap<usize, usize> {
    let (mut open, mut ends) = (Vec::new(), HashMap::new());
    for (i, t) in tags.iter().enumerate() {
        let key = (&t.package, &t.flow, t.step);
        match t.kind {
            TagKind::Entry | TagKind::Resume => open.push((i, key)),
            TagKind::Schedule => {
                if let Some(at) = open.iter().rposition(|&(_, k)| k == key) {
                    ends.insert(open.remove(at).0, i);
                }
            }
            _ => {}
        }
    }
    ends
}

pub fn observe(receipts: &[Receipt]) -> Vec<Observation> {
    let by_id: HashMap<[u8; 32], &Receipt> = receipts.iter().map(|r| (r.id, r)).collect();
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
        let tags: Vec<Tag> = r.logs.iter().filter_map(|l| Tag::parse(l)).collect();
        let ends = schedule_tags(&tags);
        for (i, tag) in tags.iter().enumerate() {
            let observation = |step: u16, measured: Measured, gas: u64| Observation {
                package: tag.package.clone(),
                flow: tag.flow.clone(),
                step,
                measured,
                gas,
                layout: None,
                setting: None,
                overridden: false,
                prebuilt: false,
                settings_unknown: false,
            };
            match tag.kind {
                TagKind::Entry | TagKind::Resume => {
                    // The receipt's own settings are known when it ends, on
                    // its own schedule tag. A receipt that panicked first has
                    // none: its settings are unknown, not absent.
                    let end = ends.get(&i).map(|&j| &tags[j]);
                    out.push(Observation {
                        layout: tag.get("layout").map(str::to_owned),
                        setting: end.and_then(|t| setting(t.number("setting"))),
                        overridden: end.is_some_and(|t| t.number("overridden") == 1),
                        settings_unknown: end.is_none(),
                        ..observation(tag.step, Measured::Receipt, r.gas_burnt)
                    })
                }
                TagKind::Finalize => out.push(observation(tag.step, Measured::Finalize, r.gas_burnt)),
                TagKind::Wrap => {}
                TagKind::Schedule => {
                    let mut children = r.children.iter();
                    let detached_settings = tag.numbers("detached_settings");
                    let detached_overridden = tag.numbers("detached_overridden");
                    for index in 0..tag.number("detached") as usize {
                        let Some(child) = children.next() else { break };
                        out.push(Observation {
                            setting: setting(detached_settings.get(index).copied().unwrap_or(0)),
                            overridden: detached_overridden.contains(&(index as u64)),
                            ..observation(tag.step, Measured::Detached { index }, subtree(child))
                        });
                    }
                    if tag.number("forward") == 1 {
                        if let Some(child) = children.next() {
                            out.push(Observation {
                                setting: setting(tag.number("forward_setting")),
                                overridden: tag.number("forward_overridden") == 1,
                                prebuilt: tag.number("forward_prebuilt") == 1,
                                ..observation(tag.step, Measured::Forward, subtree(child))
                            });
                        }
                        continue;
                    }
                    let next = tag.number("next") as u16;
                    let prebuilt = tag.numbers("prebuilt");
                    let call_settings = tag.numbers("call_settings");
                    let call_overridden = tag.numbers("call_overridden");
                    for index in 0..tag.number("calls") as usize {
                        let Some(child) = children.next() else { break };
                        out.push(Observation {
                            setting: setting(call_settings.get(index).copied().unwrap_or(0)),
                            overridden: call_overridden.contains(&(index as u64)),
                            prebuilt: prebuilt.contains(&(index as u64)),
                            ..observation(next, Measured::Call { index }, subtree(child))
                        });
                    }
                }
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

    fn receipt(id: u8, logs: &[&str], children: &[u8], gas: u64) -> Receipt {
        Receipt {
            id: [id; 32],
            logs: logs.iter().map(|l| (*l).to_owned()).collect(),
            children: children.iter().map(|&c| [c; 32]).collect(),
            gas_burnt: gas,
        }
    }

    fn obs(flow: &str, step: u16, measured: Measured, gas: u64) -> Observation {
        Observation {
            package: "pkg".into(),
            flow: flow.into(),
            step,
            measured,
            gas,
            layout: None,
            setting: None,
            overridden: false,
            prebuilt: false,
            settings_unknown: false,
        }
    }

    #[test]
    fn observes_steps_calls_detached_and_forwards() {
        // entry(1) -> [detached(2), call a(3) -> callee child(4), call b(5), resume(6), finalize(7)]
        // resume(6) -> [forwarded(8), wrap(9)]
        let receipts = vec![
            receipt(
                1,
                &[
                    "near-flow-profile: pkg f entry 0 layout=00000000000000aa",
                    "near-flow-profile: pkg f schedule 0 setting=7 overridden=0 next=1 calls=2 prebuilt=1 detached=1 forward=0 call_settings=0,9 call_overridden=1 detached_settings=0 detached_overridden=",
                ],
                &[2, 3, 5, 6, 7],
                10,
            ),
            receipt(2, &[], &[], 1000),
            receipt(3, &[], &[4], 20),
            receipt(4, &[], &[], 5),
            receipt(5, &[], &[], 30),
            receipt(
                6,
                &[
                    "near-flow-profile: pkg f resume 1 layout=00000000000000bb",
                    "near-flow-profile: pkg f schedule 1 detached=0 forward=1 forward_prebuilt=1 forward_setting=70",
                ],
                &[8, 9],
                40,
            ),
            receipt(7, &["near-flow-profile: pkg f finalize 1"], &[], 50),
            receipt(8, &[], &[], 60),
            receipt(9, &["near-flow-profile: - - wrap 0"], &[], 3),
        ];
        let mut got = observe(&receipts);
        got.sort_by_key(|o| (o.step, o.measured));
        let mut entry = obs("f", 0, Measured::Receipt, 10);
        entry.layout = Some("00000000000000aa".into());
        entry.setting = Some(7);
        let mut resume = obs("f", 1, Measured::Receipt, 40);
        resume.layout = Some("00000000000000bb".into());
        let mut call_b = obs("f", 1, Measured::Call { index: 1 }, 30);
        call_b.setting = Some(9);
        call_b.overridden = true;
        call_b.prebuilt = true;
        let mut forward = obs("f", 1, Measured::Forward, 60);
        forward.setting = Some(70);
        forward.prebuilt = true;
        assert_eq!(
            got,
            vec![
                entry,
                obs("f", 0, Measured::Detached { index: 0 }, 1000),
                resume,
                obs("f", 1, Measured::Finalize, 50),
                obs("f", 1, Measured::Call { index: 0 }, 25),
                call_b,
                forward,
            ]
        );
    }

    #[test]
    fn apply_takes_the_worst_plus_margin_and_round_trips() {
        let mut lock = Lockfile::new();
        let mut receipt = obs("f", 1, Measured::Receipt, 7);
        receipt.layout = Some("01".into());
        let mut call = obs("f", 1, Measured::Call { index: 1 }, 10);
        call.prebuilt = true;
        lock.apply(
            &[
                obs("f", 0, Measured::Receipt, 100),
                obs("f", 0, Measured::Receipt, 200),
                call,
                receipt.clone(),
            ],
            Margin { percent: 20, floor: 0 },
        );
        assert_eq!(lock.step("f", 0).unwrap().receipt, Some(240));
        let step = lock.step("f", 1).unwrap();
        assert_eq!(step.calls, vec![0, 12]);
        assert_eq!(step.prebuilt, vec![1]);
        assert_eq!(step.receipt, Some(9));
        assert_eq!(step.layout.as_deref(), Some("01"));
        assert_eq!(Lockfile::parse(&lock.render()).unwrap(), lock);

        // A new layout drops the step's old bounds.
        receipt.layout = Some("02".into());
        lock.apply(&[receipt], Margin { percent: 0, floor: 0 });
        let step = lock.step("f", 1).unwrap();
        assert!(step.calls.is_empty());
        assert_eq!((step.layout.as_deref(), step.receipt), (Some("02"), Some(7)));
    }

    /// Settings observed at run time are part of the bound: a hint or
    /// near-sdk's static gas raises it, an override sets it.
    #[test]
    fn settings_raise_or_set_bounds() {
        let mut lock = Lockfile::new();
        let mut hinted = obs("f", 1, Measured::Call { index: 0 }, 10);
        hinted.setting = Some(50);
        let mut overridden = obs("f", 1, Measured::Call { index: 1 }, 10);
        overridden.setting = Some(5);
        overridden.overridden = true;
        let mut low_hint = obs("f", 1, Measured::Call { index: 2 }, 10);
        low_hint.setting = Some(3);
        lock.apply(&[hinted, overridden.clone(), low_hint], Margin { percent: 20, floor: 0 });
        assert_eq!(lock.step("f", 1).unwrap().calls, vec![50, 5, 12]);
        let weak = weak_settings(&[overridden]);
        assert!(weak[0].contains("gas override of 5 is below the 10 gas it used"), "{weak:?}");
    }

    /// An override sets a bound only when every run had it: a run without
    /// one, on a path where it isn't written, keeps its usage in the bound.
    #[test]
    fn an_override_on_some_runs_is_a_floor() {
        let mut overridden = obs("f", 1, Measured::Call { index: 0 }, 4);
        overridden.setting = Some(5);
        overridden.overridden = true;
        let mut lock = Lockfile::new();
        lock.apply(
            &[overridden, obs("f", 1, Measured::Call { index: 0 }, 20)],
            Margin { percent: 0, floor: 0 },
        );
        assert_eq!(lock.step("f", 1).unwrap().calls, vec![20]);
    }

    /// A receipt that panicked before logging its settings neither has nor
    /// lacks its step's `gas_override!`: the override stays exact.
    #[test]
    fn a_panicked_receipt_keeps_its_steps_override() {
        let receipts = vec![
            receipt(
                1,
                &[
                    "near-flow-profile: pkg f resume 1 layout=00000000000000aa",
                    "near-flow-profile: pkg f schedule 1 setting=3 overridden=1 detached=0 forward=0",
                ],
                &[],
                2,
            ),
            receipt(2, &["near-flow-profile: pkg f resume 1 layout=00000000000000aa"], &[], 10),
        ];
        let mut lock = Lockfile::new();
        lock.apply(&observe(&receipts), Margin { percent: 20, floor: 0 });
        assert_eq!(lock.step("f", 1).unwrap().receipt, Some(3));
    }

    /// A flow entered twice in one receipt: each entry takes the schedule tag
    /// its own run ended with, the inner one's first.
    #[test]
    fn a_flow_entered_twice_pairs_its_tags_by_nesting() {
        let receipts = vec![receipt(
            1,
            &[
                "near-flow-profile: pkg f entry 0 layout=00000000000000aa",
                "near-flow-profile: pkg f entry 0 layout=00000000000000aa",
                "near-flow-profile: pkg f schedule 0 setting=2 overridden=1 detached=0 forward=0",
                "near-flow-profile: pkg f schedule 0 setting=9 overridden=0 detached=0 forward=0",
            ],
            &[],
            10,
        )];
        let got: Vec<_> = observe(&receipts).into_iter().map(|o| (o.setting, o.overridden)).collect();
        assert_eq!(got, vec![(Some(9), false), (Some(2), true)], "outer first, as logged");
    }

    /// A failed run may stop before an item's worst path: its observations
    /// raise bounds, never lower them.
    #[test]
    fn a_failed_run_only_raises_bounds() {
        let margin = Margin { percent: 0, floor: 0 };
        let mut lock = Lockfile::new();
        lock.apply(&[obs("f", 1, Measured::Receipt, 40), obs("f", 1, Measured::Finalize, 10)], margin);
        lock.raise(&[obs("f", 1, Measured::Receipt, 15), obs("f", 1, Measured::Finalize, 12)], margin);
        let step = lock.step("f", 1).unwrap();
        assert_eq!((step.receipt, step.finalize), (Some(40), Some(12)));
    }

    /// `--check` fails on a setting its bound doesn't cover, which would
    /// panic in production, and on an override the bound no longer matches.
    #[test]
    fn violations_report_settings_over_their_bound() {
        let margin = Margin { percent: 0, floor: 0 };
        let mut lock = Lockfile::new();
        lock.apply(&[obs("f", 1, Measured::Call { index: 0 }, 10)], margin);
        let mut raised = obs("f", 1, Measured::Call { index: 0 }, 10);
        raised.setting = Some(50);
        let v = lock.violations(&[raised]);
        assert!(v.len() == 1 && v[0].contains("gas setting of 50 gas, but its bound is 10"), "{v:?}");
        let mut lowered = obs("f", 1, Measured::Call { index: 0 }, 5);
        lowered.setting = Some(8);
        lowered.overridden = true;
        let v = lock.violations(&[lowered]);
        assert!(v.len() == 1 && v[0].contains("gas override of 8 gas"), "{v:?}");
    }

    /// A flow entered from another flow's step logs its own schedule tag in
    /// the same receipt: each receipt observation takes its own flow's.
    #[test]
    fn a_nested_flows_settings_stay_its_own() {
        let receipts = vec![receipt(
            1,
            &[
                "near-flow-profile: pkg outer entry 0 layout=00000000000000aa",
                "near-flow-profile: pkg inner entry 0 layout=00000000000000bb",
                "near-flow-profile: pkg inner schedule 0 setting=2 overridden=1 detached=0 forward=0",
                "near-flow-profile: pkg outer schedule 0 setting=9 overridden=0 detached=0 forward=0",
            ],
            &[],
            10,
        )];
        let got = observe(&receipts);
        let setting = |flow: &str| {
            let o = got.iter().find(|o| o.flow == flow && o.measured == Measured::Receipt).unwrap();
            (o.setting, o.overridden)
        };
        assert_eq!(setting("outer"), (Some(9), false));
        assert_eq!(setting("inner"), (Some(2), true));
    }

    #[test]
    fn the_margin_has_a_floor() {
        let m = Margin { percent: 20, floor: 1_000 };
        assert_eq!(m.bound(2_000), 3_000, "20% of 2000 is below the floor");
        assert_eq!(m.bound(10_000), 12_000);
    }

    #[test]
    fn violations_report_overruns_and_missing_bounds() {
        let mut lock = Lockfile::new();
        lock.apply(&[obs("f", 1, Measured::Receipt, 100)], Margin { percent: 0, floor: 0 });
        let v = lock.violations(&[obs("f", 1, Measured::Receipt, 101), obs("f", 1, Measured::Finalize, 1)]);
        assert_eq!(v.len(), 2, "{v:?}");
        assert!(v[0].contains("over its bound of 100"), "{}", v[0]);
        assert!(v[1].contains("no bound"), "{}", v[1]);
        assert!(lock.violations(&[obs("f", 1, Measured::Receipt, 100)]).is_empty());
    }

    #[test]
    fn weak_hints_are_those_below_measured_usage() {
        let mut low = obs("f", 1, Measured::Call { index: 0 }, 50);
        low.setting = Some(40);
        let mut high = obs("f", 2, Measured::Receipt, 50);
        high.setting = Some(60);
        let weak = weak_settings(&[low, high]);
        assert_eq!(weak.len(), 1, "{weak:?}");
        assert!(weak[0].contains("step 1 call 0: gas hint of 40 is below the 50 gas it used"), "{}", weak[0]);
    }

    #[test]
    fn rejects_other_versions() {
        assert!(Lockfile::parse("version = 1\n").is_err());
        assert!(Lockfile::parse("version = 2\n").is_ok());
    }
}
