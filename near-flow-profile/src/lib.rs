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
pub const VERSION: u32 = 3;

/// Added to the worst observed usage to get a bound, in percent.
pub const DEFAULT_MARGIN_PERCENT: u64 = 20;

/// The least margin added to any bound, in gas: 0.25 Tgas.
pub const DEFAULT_MARGIN_FLOOR: u64 = 250_000_000_000;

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
    /// The size of the profiled Wasm, in bytes. Contract loading is charged
    /// per byte, so a release build larger than this can exceed the bounds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_size: Option<u64>,
    /// The contract-wide receipts every flow can create: `__flow_note`,
    /// `__flow_reject` and `__flow_wrap`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reject: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrap: Option<u64>,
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
    /// Like every receipt's bound, its code only: what creating the receipts
    /// it creates costs is the protocol's, in [`fees`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<u64>,
    /// The finalizer after the resume receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finalize: Option<u64>,
    /// The awaited calls this step resumes from, in order: what each call's
    /// static gas pays for, its receipt and every receipt it causes.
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
        Lockfile { version: VERSION, ..Lockfile::default() }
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
        if let Some(size) = observations.iter().filter(|o| o.measured == Measured::Code).map(|o| o.gas).max()
        {
            self.code_size = Some(if raise_only { self.code_size.unwrap_or(0).max(size) } else { size });
        }
        for o in observations {
            let Some(layout) = &o.layout else { continue };
            let step =
                self.flows.entry(o.flow.clone()).or_default().steps.entry(o.step.to_string()).or_default();
            if step.layout.as_ref() != Some(layout) {
                *step = StepGas { layout: Some(layout.clone()), ..Default::default() };
            }
        }
        for (key, worst) in worst(observations).into_iter().filter(|(k, _)| k.measured != Measured::Code) {
            let new = worst.bound(margin);
            let bound = |old: Option<u64>| if raise_only { old.unwrap_or(0).max(new) } else { new };
            let shared = match key.measured {
                Measured::Note => Some(&mut self.note),
                Measured::Reject => Some(&mut self.reject),
                Measured::Wrap => Some(&mut self.wrap),
                _ => None,
            };
            if let Some(slot) = shared {
                *slot = Some(bound(*slot));
                continue;
            }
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
                Measured::Code | Measured::Note | Measured::Reject | Measured::Wrap => {}
            }
        }
    }

    /// A release build of `bytes` bytes, compared with the profiled Wasm.
    pub fn code_violation(&self, bytes: u64) -> Option<String> {
        match self.code_size {
            Some(profiled) if bytes <= profiled => None,
            Some(profiled) => Some(format!(
                "the release Wasm is {bytes} bytes, larger than the {profiled} bytes profiled: contract loading \
                 is charged per byte, so profile the build you deploy"
            )),
            None => Some(format!("{FILE_NAME} records no profiled Wasm size")),
        }
    }

    /// Observations above their locked bound, or with no bound at all.
    pub fn violations(&self, observations: &[Observation]) -> Vec<String> {
        let mut out = Vec::new();
        for (key, worst) in worst(observations).into_iter().filter(|(k, _)| k.measured != Measured::Code) {
            let step = self.step(&key.flow, key.step);
            let bound = match key.measured {
                Measured::Receipt => step.and_then(|s| s.receipt),
                Measured::Finalize => step.and_then(|s| s.finalize),
                Measured::Forward => step.and_then(|s| s.forward),
                Measured::Call { index } => step.and_then(|s| s.calls.get(index).copied()),
                Measured::Detached { index } => step.and_then(|s| s.detached.get(index).copied()),
                Measured::Note => self.note,
                Measured::Reject => self.reject,
                Measured::Wrap => self.wrap,
                Measured::Code => None,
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
            Measured::Code => f.write_str("the contract's Wasm"),
            Measured::Note => f.write_str("`__flow_note`"),
            Measured::Reject => f.write_str("`__flow_reject`"),
            Measured::Wrap => f.write_str("`__flow_wrap`"),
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
    Call {
        index: usize,
    },
    Detached {
        index: usize,
    },
    Forward,
    /// The deployed Wasm's size in bytes (in `gas`).
    Code,
    /// The contract-wide receipts, any flow's (`flow` is empty).
    Note,
    Reject,
    Wrap,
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
    Note,
    Reject,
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
            "note" => TagKind::Note,
            "reject" => TagKind::Reject,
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
    pub id: String,
    pub logs: Vec<String>,
    /// Receipts this one created, in creation order.
    pub children: Vec<String>,
    pub gas_burnt: u64,
    /// Its gas profile's total: what it spent from its prepaid gas, without
    /// its own execution fee, which its creator prepaid.
    pub spent: u64,
    /// Of `spent`, the fees for creating the receipts it created.
    pub creating: u64,
    /// A gas refund, which the protocol creates and nobody's gas pays for.
    pub refund: bool,
}

impl Receipt {
    /// Its own code: what it spent other than creating receipts.
    fn code(&self) -> u64 {
        self.spent.saturating_sub(self.creating)
    }

    /// Its execution fee, which its creator prepaid.
    fn own_fee(&self) -> u64 {
        self.gas_burnt.saturating_sub(self.spent)
    }
}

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

/// Measures every generated receipt among one transaction's receipts.
/// `package` names the contract of receipts whose tags don't, the
/// contract-wide ones, when no receipt with a tag created them.
pub fn observe(receipts: &[Receipt], package: Option<&str>) -> Vec<Observation> {
    let by_id: HashMap<&str, &Receipt> = receipts.iter().map(|r| (r.id.as_str(), r)).collect();
    // What a call's static gas pays for: everything its receipt and every
    // receipt it causes burn, but its own execution fee.
    let subtree = |id: &str| -> u64 {
        let mut total = 0u64;
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            if let Some(r) = by_id.get(id).filter(|r| !r.refund) {
                total = total.saturating_add(r.gas_burnt);
                stack.extend(r.children.iter().map(String::as_str));
            }
        }
        total.saturating_sub(by_id.get(id).map_or(0, |r| r.own_fee()))
    };
    let mut parent_package: HashMap<&str, String> = HashMap::new();
    for r in receipts {
        if let Some(tag) = r.logs.iter().filter_map(|l| Tag::parse(l)).find(|t| t.package != "-") {
            for child in &r.children {
                parent_package.insert(child, tag.package.clone());
            }
        }
    }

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
                        ..observation(tag.step, Measured::Receipt, r.code())
                    })
                }
                TagKind::Finalize => out.push(observation(tag.step, Measured::Finalize, r.code())),
                TagKind::Note | TagKind::Reject | TagKind::Wrap => {
                    let Some(package) =
                        parent_package.get(r.id.as_str()).cloned().or(package.map(str::to_owned))
                    else {
                        continue;
                    };
                    let measured = match tag.kind {
                        TagKind::Note => Measured::Note,
                        TagKind::Reject => Measured::Reject,
                        _ => Measured::Wrap,
                    };
                    out.push(Observation {
                        package,
                        flow: String::new(),
                        ..observation(0, measured, r.code())
                    });
                }
                TagKind::Schedule => {
                    let mut children =
                        r.children.iter().filter(|c| by_id.get(c.as_str()).is_some_and(|c| !c.refund));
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

/// near-flow's cost model: protocol fees, calibrated prices and the
/// defaults unprofiled flows get. `near-flow` embeds this same source ([`COSTS_SOURCE`]).
pub mod costs;
pub use costs::fees;

/// The source of [`costs`], for `near_flow_macros::costs!()`.
pub const COSTS_SOURCE: &str = include_str!("costs.rs");

pub use costs::messages::MAX_LINE;

#[cfg(feature = "sandbox")]
mod rpc {
    use serde::{Deserialize, Serialize};

    #[derive(Serialize)]
    struct Request<'a, P> {
        jsonrpc: &'a str,
        id: &'a str,
        method: &'a str,
        params: P,
    }

    #[derive(Serialize)]
    struct TxStatus<'a> {
        tx_hash: String,
        sender_account_id: &'a str,
        wait_until: &'a str,
    }

    #[derive(Serialize)]
    struct Finality<'a> {
        finality: &'a str,
    }

    #[derive(Deserialize)]
    struct Response<T> {
        result: Option<T>,
        error: Option<serde_json::Value>,
    }

    #[derive(Deserialize)]
    struct TxResult {
        receipts_outcome: Vec<OutcomeWithId>,
        receipts: Vec<ReceiptView>,
    }

    #[derive(Deserialize)]
    struct OutcomeWithId {
        id: String,
        outcome: Outcome,
    }

    #[derive(Deserialize)]
    struct Outcome {
        logs: Vec<String>,
        receipt_ids: Vec<String>,
        gas_burnt: u64,
        metadata: Metadata,
    }

    #[derive(Deserialize)]
    struct Metadata {
        #[serde(default)]
        gas_profile: Option<Vec<Cost>>,
    }

    #[derive(Deserialize)]
    struct Cost {
        cost_category: String,
        cost: String,
        gas_used: String,
    }

    #[derive(Deserialize)]
    struct ReceiptView {
        receipt_id: String,
        predecessor_id: String,
    }

    #[derive(Deserialize)]
    struct ProtocolConfig {
        protocol_version: u32,
        runtime_config: RuntimeConfig,
    }

    #[derive(Deserialize)]
    struct RuntimeConfig {
        transaction_costs: TransactionCosts,
        wasm_config: WasmConfig,
    }

    #[derive(Deserialize)]
    struct WasmConfig {
        ext_costs: std::collections::HashMap<String, u64>,
    }

    #[derive(Deserialize)]
    struct TransactionCosts {
        action_receipt_creation_config: Fee,
        data_receipt_creation_config: DataFees,
        action_creation_config: ActionFees,
    }

    #[derive(Deserialize)]
    struct DataFees {
        base_cost: Fee,
        cost_per_byte: Fee,
    }

    #[derive(Deserialize)]
    struct ActionFees {
        function_call_cost: Fee,
        function_call_cost_per_byte: Fee,
    }

    #[derive(Deserialize, Debug, PartialEq, Eq)]
    struct Fee {
        send_sir: u64,
        send_not_sir: u64,
        execution: u64,
    }

    async fn call<P: Serialize, T: serde::de::DeserializeOwned>(addr: &str, method: &str, params: P) -> T {
        let request = Request { jsonrpc: "2.0", id: "near-flow-profile", method, params };
        let response: Response<T> = reqwest::Client::new()
            .post(addr)
            .json(&request)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .unwrap_or_else(|e| panic!("near-flow-profile: {method}: {e}"))
            .json()
            .await
            .unwrap_or_else(|e| panic!("near-flow-profile: {method}: {e}"));
        match response {
            Response { result: Some(r), .. } => r,
            Response { error, .. } => panic!("near-flow-profile: {method}: {error:?}"),
        }
    }

    /// Fails unless the node charges [`super::fees`] for the receipts
    /// near-flow creates.
    pub async fn check_fees(addr: &str) {
        use super::fees::*;
        let config: ProtocolConfig =
            call(addr, "EXPERIMENTAL_protocol_config", Finality { finality: "final" }).await;
        let costs = config.runtime_config.transaction_costs;
        let fee = |send: u64, execution: u64| Fee { send_sir: send, send_not_sir: send, execution };
        let expected = [
            (costs.action_receipt_creation_config, fee(ACTION_RECEIPT, ACTION_RECEIPT)),
            (costs.data_receipt_creation_config.base_cost, fee(DATA_RECEIPT, DATA_RECEIPT)),
            (
                costs.data_receipt_creation_config.cost_per_byte,
                Fee {
                    send_sir: DATA_RECEIPT_BYTE_EXEC,
                    send_not_sir: DATA_RECEIPT_BYTE_SEND,
                    execution: DATA_RECEIPT_BYTE_EXEC,
                },
            ),
            (costs.action_creation_config.function_call_cost, fee(FUNCTION_CALL_SEND, FUNCTION_CALL_EXEC)),
            (
                costs.action_creation_config.function_call_cost_per_byte,
                Fee {
                    send_sir: FUNCTION_CALL_BYTE_SEND_SIR,
                    send_not_sir: FUNCTION_CALL_BYTE_SEND,
                    execution: FUNCTION_CALL_BYTE_EXEC,
                },
            ),
        ];
        for (charged, known) in expected {
            assert_eq!(
                charged, known,
                "near-flow-profile: the sandbox (protocol version {}) charges other receipt fees than near-flow \
                 knows (protocol version 88): update `near_flow_profile::fees`",
                config.protocol_version
            );
        }
        let ext = &config.runtime_config.wasm_config.ext_costs;
        for (name, known) in [
            ("storage_read_base", STORAGE_READ_BASE),
            ("storage_read_key_byte", STORAGE_READ_KEY_BYTE),
            ("storage_read_value_byte", STORAGE_READ_VALUE_BYTE),
            ("storage_write_value_byte", STORAGE_WRITE_VALUE_BYTE),
            ("storage_write_evicted_byte", STORAGE_WRITE_EVICTED_BYTE),
            ("read_register_byte", READ_REGISTER_BYTE),
            ("write_register_byte", WRITE_REGISTER_BYTE),
            ("read_memory_byte", READ_MEMORY_BYTE),
            ("write_memory_byte", WRITE_MEMORY_BYTE),
        ] {
            assert_eq!(
                ext.get(name).copied(),
                Some(known),
                "near-flow-profile: the sandbox (protocol version {}) charges another `{name}` than near-flow \
                 knows (protocol version 88): update `near_flow_profile::fees`",
                config.protocol_version
            );
        }
    }

    /// One transaction's receipts, with their gas profiles.
    pub async fn receipts(addr: &str, tx_hash: String, signer: &str) -> Vec<super::Receipt> {
        let params = TxStatus { tx_hash, sender_account_id: signer, wait_until: "FINAL" };
        let tx: TxResult = call(addr, "EXPERIMENTAL_tx_status", params).await;
        let refunds: std::collections::HashSet<String> =
            tx.receipts.into_iter().filter(|r| r.predecessor_id == "system").map(|r| r.receipt_id).collect();
        tx.receipts_outcome
            .into_iter()
            .map(|o| {
                let costs = o.outcome.metadata.gas_profile.unwrap_or_default();
                let gas = |c: &Cost| c.gas_used.parse::<u64>().unwrap_or(0);
                // Every action cost a receipt pays is for receipts it creates,
                // but the data it returns to the receipts waiting for it.
                let creating = costs
                    .iter()
                    .filter(|c| c.cost_category == "ACTION_COST" && c.cost != "NEW_DATA_RECEIPT_BYTE")
                    .map(gas)
                    .sum();
                super::Receipt {
                    refund: refunds.contains(&o.id),
                    id: o.id,
                    logs: o.outcome.logs,
                    children: o.outcome.receipt_ids,
                    gas_burnt: o.outcome.gas_burnt,
                    spent: costs.iter().map(gas).sum(),
                    creating,
                }
            })
            .collect()
    }
}

/// Appends the observations of one transaction to the file named by
/// [`OUT_ENV`]. Does nothing when not profiling.
#[cfg(feature = "sandbox")]
pub async fn record(
    worker: &near_workspaces::Worker<near_workspaces::network::Sandbox>,
    result: &near_workspaces::result::ExecutionFinalResult,
) {
    record_as(worker, result, None).await
}

#[cfg(feature = "sandbox")]
async fn record_as(
    worker: &near_workspaces::Worker<near_workspaces::network::Sandbox>,
    result: &near_workspaces::result::ExecutionFinalResult,
    package: Option<&str>,
) {
    use std::sync::Mutex;
    static CHECKED: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let Some(path) = std::env::var_os(OUT_ENV) else { return };
    let addr = worker.rpc_addr();
    if !CHECKED.lock().unwrap().contains(&addr) {
        rpc::check_fees(&addr).await;
        CHECKED.lock().unwrap().push(addr.clone());
    }
    let tx = result.outcome();
    let receipts = rpc::receipts(&addr, tx.transaction_hash.to_string(), tx.executor_id.as_str()).await;
    append(std::path::Path::new(&path), &observe(&receipts, package))
        .expect("near-flow-profile: writing observations");
}

/// Exercises a profiled contract's `__flow_note` and `__flow_reject` with
/// the longest input near-flow sends them, and records their gas: every
/// flow can create both. Does nothing when not profiling.
#[cfg(feature = "sandbox")]
pub async fn record_own_receipts(
    worker: &near_workspaces::Worker<near_workspaces::network::Sandbox>,
    contract: &near_workspaces::Contract,
    package: &str,
) {
    if !profiling() {
        return;
    }
    for method in ["__flow_note", "__flow_reject"] {
        let result = contract
            .call(method)
            .args(vec![b'x'; MAX_LINE])
            .max_gas()
            .transact()
            .await
            .unwrap_or_else(|e| panic!("near-flow-profile: calling {method}: {e}"));
        record_as(worker, &result, Some(package)).await;
    }
}

/// Records the size of a contract's Wasm as it is deployed in sandbox tests.
/// Does nothing when not profiling.
pub fn record_code(package: &str, wasm: &[u8]) {
    let Some(path) = std::env::var_os(OUT_ENV) else { return };
    let o = Observation {
        package: package.to_owned(),
        flow: String::new(),
        step: 0,
        measured: Measured::Code,
        gas: wasm.len() as u64,
        layout: None,
        setting: None,
        overridden: false,
        prebuilt: false,
        settings_unknown: false,
    };
    append(std::path::Path::new(&path), &[o]).expect("near-flow-profile: writing observations");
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

    /// A receipt whose execution fee is zero and that creates nothing.
    fn receipt(id: u8, logs: &[&str], children: &[u8], gas: u64) -> Receipt {
        Receipt {
            id: id.to_string(),
            logs: logs.iter().map(|l| (*l).to_owned()).collect(),
            children: children.iter().map(u8::to_string).collect(),
            gas_burnt: gas,
            spent: gas,
            creating: 0,
            refund: false,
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
        let mut got = observe(&receipts, None);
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
                obs("", 0, Measured::Wrap, 3),
                resume,
                obs("f", 1, Measured::Finalize, 50),
                obs("f", 1, Measured::Call { index: 0 }, 25),
                call_b,
                forward,
            ]
        );
    }

    #[test]
    fn receipts_are_their_code_and_calls_what_their_static_gas_pays() {
        // entry(1) -> [call(2) -> callee child(3), refund(4), note(5)]
        let fee = |mut r: Receipt, burnt: u64, creating: u64| {
            r.gas_burnt = burnt;
            r.creating = creating;
            r
        };
        let mut refund = receipt(4, &[], &[], 50);
        refund.refund = true;
        let receipts = vec![
            fee(
                receipt(
                    1,
                    &[
                        "near-flow-profile: pkg f entry 0 layout=00",
                        "near-flow-profile: pkg f schedule 0 next=1 calls=1 detached=0",
                    ],
                    &[2, 4, 5],
                    700,
                ),
                1500,
                200,
            ),
            fee(receipt(2, &[], &[3], 100), 900, 0),
            receipt(3, &[], &[], 300),
            refund,
            fee(receipt(5, &["near-flow-profile: - - note 0"], &[], 40), 900, 0),
        ];
        let got = observe(&receipts, None);
        let gas = |m: Measured| got.iter().find(|o| o.measured == m).map(|o| (o.package.as_str(), o.gas));
        // What it spent (700), less creating receipts (200); its own fee isn't its gas.
        assert_eq!(gas(Measured::Receipt), Some(("pkg", 500)));
        // The call and its child burn 1200, of which 800 is the call's own fee.
        assert_eq!(gas(Measured::Call { index: 0 }), Some(("pkg", 400)));
        assert_eq!(gas(Measured::Note), Some(("pkg", 40)), "its creator names the contract");
        assert!(observe(&receipts[4..], None).is_empty());
        assert_eq!(observe(&receipts[4..], Some("other"))[0].package, "other");
    }

    #[test]
    fn contract_wide_receipts_have_one_bound() {
        let mut lock = Lockfile::new();
        lock.apply(
            &[obs("", 0, Measured::Reject, 10), obs("", 0, Measured::Reject, 30)],
            Margin { percent: 0, floor: 5 },
        );
        assert_eq!((lock.reject, lock.note), (Some(35), None));
        assert!(lock.violations(&[obs("", 0, Measured::Note, 1)])[0].contains("`__flow_note`"));
        assert_eq!(Lockfile::parse(&lock.render()).unwrap(), lock);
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
        lock.apply(&observe(&receipts, None), Margin { percent: 20, floor: 0 });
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
        let got: Vec<_> = observe(&receipts, None).into_iter().map(|o| (o.setting, o.overridden)).collect();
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
        let got = observe(&receipts, None);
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
    fn the_profiled_code_size_is_recorded_and_checked() {
        let mut lock = Lockfile::new();
        lock.apply(
            &[obs("", 0, Measured::Code, 900), obs("", 0, Measured::Code, 1000)],
            Margin { percent: DEFAULT_MARGIN_PERCENT, floor: DEFAULT_MARGIN_FLOOR },
        );
        assert_eq!(lock.code_size, Some(1000));
        assert!(lock.flows.is_empty());
        assert_eq!(lock.code_violation(1000), None);
        assert!(lock.code_violation(1001).unwrap().contains("larger than the 1000 bytes profiled"));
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
        assert!(Lockfile::parse("version = 2\n").is_err());
        assert!(Lockfile::parse("version = 3\n").is_ok());
    }
}
