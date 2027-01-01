//! Gas profiling for near-flow.
//!
//! * [`Lockfile`]: the `flow-gas.lock` format. `#[near_flow::flow]` reads it
//!   at compile time; `cargo near-flow profile` writes it.
//! * [`sandbox`] (feature `sandbox`): runs a sandbox test, deploying
//!   contracts built with `cargo near build`. Under `cargo near-flow
//!   profile`, it turns the receipts of contracts built with near-flow's
//!   `profile` feature into [`Observation`]s.

#![warn(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use serde::{Deserialize, Serialize};

/// The lockfile's name, beside the contract crate's `Cargo.toml`.
pub const FILE_NAME: &str = "flow-gas.lock";

/// Lockfile format version.
pub const VERSION: u32 = 6;

/// Added to the worst observed usage to get a bound, in percent.
pub const DEFAULT_MARGIN_PERCENT: u64 = 20;

/// The least margin added to any bound, in gas: 0.25 Tgas.
pub const DEFAULT_MIN_MARGIN: u64 = 250_000_000_000;

/// What a bound adds to the worst observation: `percent` of it, but at least
/// `min` gas, so small receipts get real slack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Margin {
    /// The share of the observation added, in percent.
    pub percent: u64,
    /// The least gas added.
    pub min: u64,
}

impl Margin {
    /// The bound for a worst observation of `gas`.
    pub fn bound(&self, gas: u64) -> u64 {
        let scaled = (u128::from(gas) * u128::from(self.percent)).div_ceil(100);
        let extra = u64::try_from(scaled).unwrap_or(u64::MAX).max(self.min);
        gas.saturating_add(extra)
    }
}

/// Environment variable naming the file that the [`sandbox`] runner appends
/// observations to. `cargo near-flow profile` sets it; when it is unset,
/// nothing is recorded.
pub const OUT_ENV: &str = "NEAR_FLOW_PROFILE";

/// The feature of near-flow that contracts must be built with while
/// profiling (`near-flow/profile`, through whatever name a contract gives
/// the dependency). It implies `trace`, so bounds hold for traced
/// deployments.
pub const CONTRACT_FEATURE: &str = "profile";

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
    /// The format version, [`VERSION`] when written.
    pub version: u32,
    /// The size of the profiled Wasm, in bytes. Contract loading is charged
    /// per byte, so a release build larger than this can exceed the bounds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_size: Option<u64>,
    /// The cargo-near that built the profiled Wasm, as `cargo near
    /// --version` gives it. Another version can build other bytes, so
    /// `code_size` and the bounds hold for this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo_near_version: Option<String>,
    /// The Rust compiler that built the profiled Wasm, as `rustc --version`
    /// gives it, for the same reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rustc_version: Option<String>,
    /// The bound for `__flow_note`, a contract-wide receipt every flow can
    /// create.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<u64>,
    /// The bound for `__flow_reject`, likewise contract-wide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reject: Option<u64>,
    /// The bound for `__flow_wrap`, likewise contract-wide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrap: Option<u64>,
    /// Each flow's bounds, by the flow's name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub flows: BTreeMap<String, FlowGas>,
}

/// One flow's bounds in a [`Lockfile`].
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
    /// it creates costs is the protocol's, in
    /// [`fees`](near_flow_gas::costs::fees).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<u64>,
    /// The finalizer after the resume receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finalize: Option<u64>,
    /// The awaited calls this step resumes from, in order: what each call's
    /// static gas pays for, its receipt and every receipt it causes. `None`
    /// for a call no test made (written `"unprofiled"`): any number, 0
    /// included, is a bound.
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "bounds")]
    pub calls: Vec<Option<u64>>,
    /// Indices into `calls` of calls built with near-sdk's builder
    /// (`.returns::<R>()` and friends), whose static gas near-flow can't set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prebuilt: Vec<usize>,
    /// Calls this step's receipt detaches, in order, with every receipt each
    /// one causes.
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "bounds")]
    pub detached: Vec<Option<u64>>,
    /// A call this step's receipt forwards to, with every receipt it causes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forward: Option<u64>,
    /// The `forward` call is built with near-sdk's builder, like `prebuilt`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forward_prebuilt: bool,
    /// Per awaited call, the depth its `.reserve_depth::<N>()` reserves: how
    /// many times it may come back to its own call site, nested ([ADR 0010](https://github.com/encody/near-flow/blob/main/docs/adr/0010-calls-that-come-back.md)).
    /// Empty when no call reserves one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depths: Vec<u32>,
    /// Per awaited call that reserves a depth, the gas one level of its
    /// recursion burns outside the flow's own receipts, which the flow's
    /// minimum covers: other contracts' code. With the flow's minimum, it
    /// makes the level the budget reserves `N + 1` of.
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "bounds")]
    pub levels: Vec<Option<u64>>,
}

impl StepGas {
    /// Awaited call `i`'s reserved depth.
    pub fn depth(&self, i: usize) -> u32 {
        self.depths.get(i).copied().unwrap_or(0)
    }

    /// Awaited call `i`'s gas per level, if it reserves a depth and was
    /// profiled.
    pub fn level(&self, i: usize) -> Option<u64> {
        self.levels.get(i).copied().flatten()
    }

    /// What of the step, beyond its numbers, decides the code near-flow
    /// generates: how many calls and detached calls it plans for, which
    /// were built with near-sdk's builder, and the depths its calls reserve. A profiling build reads the
    /// numbers in a way that leaves its code the same
    /// (`near_flow::__private::Planned`), but not these.
    fn shape(&self) -> (usize, usize, &[usize], bool, &[u32]) {
        (self.calls.len(), self.detached.len(), &self.prebuilt, self.forward_prebuilt, &self.depths)
    }

    /// Awaited call `i`'s bound, if profiled.
    pub fn call(&self, i: usize) -> Option<u64> {
        self.calls.get(i).copied().flatten()
    }

    /// Detached call `i`'s bound, if profiled.
    pub fn detached_call(&self, i: usize) -> Option<u64> {
        self.detached.get(i).copied().flatten()
    }
}

/// A list of bounds in which some items may be unprofiled: TOML has no null,
/// so those are written as the string `"unprofiled"`, which no bound can be
/// mistaken for.
mod bounds {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    const UNPROFILED: &str = "unprofiled";

    #[derive(Serialize, Deserialize)]
    #[serde(untagged)]
    enum Item {
        Bound(u64),
        Unprofiled(String),
    }

    pub fn serialize<S: Serializer>(v: &[Option<u64>], s: S) -> Result<S::Ok, S::Error> {
        let items: Vec<Item> =
            v.iter().map(|b| b.map_or_else(|| Item::Unprofiled(UNPROFILED.into()), Item::Bound)).collect();
        items.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Option<u64>>, D::Error> {
        Vec::<Item>::deserialize(d)?
            .into_iter()
            .map(|i| match i {
                Item::Bound(b) => Ok(Some(b)),
                Item::Unprofiled(s) if s == UNPROFILED => Ok(None),
                Item::Unprofiled(s) => Err(serde::de::Error::custom(format!(
                    "expected a bound or \"{UNPROFILED}\", got \"{s}\""
                ))),
            })
            .collect()
    }
}

/// Why [`Lockfile::parse`] couldn't read a lockfile.
#[derive(Debug)]
pub struct ParseError {
    message: String,
    other_version: bool,
}

impl ParseError {
    /// The file is a lockfile of an older format version: profiling replaces
    /// it rather than reading it. A newer one is an error, so that an old
    /// `cargo near-flow` doesn't rewrite a newer project's lockfile.
    pub fn is_other_version(&self) -> bool {
        self.other_version
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ParseError {}

/// What [`Lockfile::load`] found.
#[derive(Clone, Debug, PartialEq)]
pub enum Loaded {
    /// There is no lockfile.
    Missing,
    /// A lockfile of an older format version, which profiling replaces.
    Replaced,
    /// A lockfile of the current format.
    Current(Lockfile),
}

impl Loaded {
    /// The lockfile, if a current one was found.
    pub fn lockfile(self) -> Option<Lockfile> {
        match self {
            Loaded::Current(lock) => Some(lock),
            Loaded::Missing | Loaded::Replaced => None,
        }
    }
}

const HEADER: &str =
    "# Per-step gas bounds (gas units) for near-flow, written by `cargo near-flow profile`:\n\
# the worst usage observed in sandbox tests plus a margin. Regenerate it rather than editing it.\n\n";

impl Lockfile {
    /// An empty lockfile of the current format.
    pub fn new() -> Self {
        Lockfile { version: VERSION, ..Lockfile::default() }
    }

    /// Reads a lockfile from its text.
    pub fn parse(text: &str) -> Result<Self, ParseError> {
        let error = |message: String, other_version: bool| ParseError { message, other_version };
        let full = match toml::from_str::<Lockfile>(text) {
            Ok(lock) if lock.version == VERSION => return Ok(lock),
            full => full,
        };
        // Another version's fields may not parse: its version says why.
        #[derive(Deserialize)]
        struct Version {
            #[serde(default)]
            version: u32,
        }
        let version = toml::from_str::<Version>(text).map_err(|e| error(e.to_string(), false))?.version;
        if version != VERSION {
            let (age, what) = if version < VERSION {
                ("older", "regenerate it with `cargo near-flow profile`")
            } else {
                ("newer", "it was written by a newer `cargo near-flow`")
            };
            return Err(error(
                format!(
                    "{FILE_NAME} has format version {version}, {age} than the {VERSION} that near-flow-profile {} \
                     reads: {what}. cargo-near-flow and near-flow must have the same 0.x version",
                    env!("CARGO_PKG_VERSION"),
                ),
                version < VERSION,
            ));
        }
        full.map_err(|e| error(e.to_string(), false))
    }

    /// The lockfile at `path`. One of an older format version is `Replaced`
    /// (read as none) when `replace_other_version`: while profiling, which
    /// regenerates it.
    pub fn load(path: &std::path::Path, replace_other_version: bool) -> Result<Loaded, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Loaded::Missing),
            Err(e) => return Err(format!("reading {}: {e}", path.display())),
        };
        match Lockfile::parse(&text) {
            Ok(lock) => Ok(Loaded::Current(lock)),
            Err(e) if replace_other_version && e.is_other_version() => Ok(Loaded::Replaced),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// The lockfile's text, with its header comment.
    pub fn render(&self) -> String {
        let body = toml::to_string(self).expect("near-flow-profile: lockfile serializes");
        format!("{HEADER}{body}")
    }

    /// The bounds of step `step` of `flow`, if it has any.
    pub fn step(&self, flow: &str, step: u16) -> Option<&StepGas> {
        self.flows.get(flow)?.steps.get(&step.to_string())
    }

    /// Replaces the bounds of every measured item with the worst
    /// observation plus `margin`, raised to the largest gas setting observed
    /// for it, or exactly its `exact_gas`. Items not observed keep their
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
        if let Some(size) = code_size(observations) {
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
                    let b = bound(step.call(index));
                    set_index(&mut step.calls, index, b);
                    let depth = if raise_only { step.depth(index).max(worst.depth) } else { worst.depth };
                    if depth > 0 || index < step.depths.len() {
                        if step.depths.len() <= index {
                            step.depths.resize(index + 1, 0);
                        }
                        step.depths[index] = depth;
                    }
                    if depth > 0 {
                        let level = margin.bound(worst.level);
                        let level =
                            if raise_only { step.level(index).unwrap_or(0).max(level) } else { level };
                        set_index(&mut step.levels, index, level);
                    } else if index < step.levels.len() {
                        step.levels[index] = None;
                    }
                    while step.depths.last() == Some(&0) {
                        step.depths.pop();
                    }
                    while step.levels.last() == Some(&None) {
                        step.levels.pop();
                    }
                    step.prebuilt.retain(|&i| i != index);
                    if worst.prebuilt {
                        step.prebuilt.push(index);
                        step.prebuilt.sort_unstable();
                    }
                }
                Measured::Detached { index } => {
                    let b = bound(step.detached_call(index));
                    set_index(&mut step.detached, index, b)
                }
                Measured::Code | Measured::Note | Measured::Reject | Measured::Wrap => {}
            }
        }
    }

    /// Whether a build with this lockfile generates other code than one
    /// with `before` (none, if `None`): whether a step's shape changed: how
    /// many calls and detached calls it plans for, and which were built with
    /// near-sdk's builder. A step of `before` with another layout
    /// is for other code, so the build ignores it, as one that isn't there.
    pub fn reshapes(&self, before: Option<&Lockfile>) -> bool {
        let empty = StepGas::default();
        self.flows.iter().any(|(flow, gas)| {
            gas.steps.iter().any(|(n, step)| {
                let old = before
                    .and_then(|b| b.flows.get(flow)?.steps.get(n))
                    .filter(|old| old.layout == step.layout)
                    .unwrap_or(&empty);
                old.shape() != step.shape()
            })
        })
    }

    /// A release build whose compiler isn't the one profiled. The Wasm
    /// names its compiler: the standard library's source paths in its panic
    /// messages are `/rustc/<commit>/library/..`. One that names none, or a
    /// `rustc_version` with no commit (a local build of rustc), passes.
    pub fn compiler_violation(&self, wasm: &[u8]) -> Option<String> {
        let profiled = self.rustc_version.as_deref()?;
        let short = profiled.split_once('(')?.1.split_whitespace().next()?;
        let built = rustc_commit(wasm)?;
        (!built.starts_with(short)).then(|| {
            format!(
                "the release Wasm was built by the Rust compiler at commit {}, but it was profiled with \
                 `{profiled}`: another compiler builds other code, which uses other gas. Profile with the \
                 Rust you deploy with (the reproducible-build image's, in rust-toolchain.toml)",
                &built[..short.len()]
            )
        })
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

    /// Observations above their locked bound, or with no bound at all. A
    /// Wasm smaller than `code_size` passes, as in
    /// [`Lockfile::code_violation`]: loading it costs less.
    pub fn violations(&self, observations: &[Observation]) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(bytes) = code_size(observations) {
            match self.code_size {
                Some(recorded) if bytes <= recorded => {}
                Some(recorded) => out.push(format!(
                    "the profiled Wasm is {bytes} bytes, larger than the {recorded} bytes recorded: contract \
                     loading is charged per byte"
                )),
                None => out.push(format!("{FILE_NAME} records no profiled Wasm size")),
            }
        }
        for (key, worst) in worst(observations).into_iter().filter(|(k, _)| k.measured != Measured::Code) {
            let step = self.step(&key.flow, key.step);
            let bound = match key.measured {
                Measured::Receipt => step.and_then(|s| s.receipt),
                Measured::Finalize => step.and_then(|s| s.finalize),
                Measured::Forward => step.and_then(|s| s.forward),
                Measured::Call { index } => step.and_then(|s| s.call(index)),
                Measured::Detached { index } => step.and_then(|s| s.detached_call(index)),
                Measured::Note => self.note,
                Measured::Reject => self.reject,
                Measured::Wrap => self.wrap,
                Measured::Code => None,
            };
            let gas = worst.gas;
            match (bound, worst.setting) {
                (None, _) => out.push(format!("{key}: used {gas} gas, and {FILE_NAME} has no bound for it")),
                // An exact setting is its bound whatever was used: below
                // the usage, it's a warning (`settings_below_usage`), which
                // profiling again wouldn't change.
                (Some(b), _) if gas > b && !worst.exact => {
                    out.push(format!("{key}: used {gas} gas, over its bound of {b}"))
                }
                // A run would panic asking for more than its plan, or a
                // changed exact setting would be reserved at its old value.
                (Some(b), Some(setting)) if setting > b || (worst.exact && setting != b) => {
                    let what = if worst.exact { "exact_gas" } else { "reserve_gas" };
                    out.push(format!("{key}: `{what}` of {setting} gas, but its bound is {b}"))
                }
                _ => {}
            }
            // A call's reserved depth, and what a level of it burns (ADR 0010).
            if let Measured::Call { index } = key.measured {
                let (depth, level) = step.map_or((0, None), |s| (s.depth(index), s.level(index)));
                if worst.depth != depth {
                    out.push(format!(
                        "{key}: reserves a depth of {}, but {FILE_NAME} records {depth}",
                        worst.depth
                    ));
                } else if depth > 0 {
                    match level {
                        Some(l) if worst.level <= l => {}
                        Some(l) => out
                            .push(format!("{key}: a level needs {} gas, over its bound of {l}", worst.level)),
                        None => out.push(format!("{key}: {FILE_NAME} has no bound for a level of it")),
                    }
                }
            }
        }
        out
    }
}

/// Awaited calls whose recursion the tests contradict ([ADR 0010](https://github.com/encody/near-flow/blob/main/docs/adr/0010-calls-that-come-back.md)): one that
/// came back to its own call site deeper than the depth it reserves, and
/// one that reserves a depth no test made it use. Profiling again can't fix
/// either: the code or the tests have to change.
pub fn depth_problems(observations: &[Observation]) -> Vec<String> {
    worst(observations)
        .into_iter()
        .filter(|(k, _)| matches!(k.measured, Measured::Call { .. }))
        .filter_map(|(key, w)| {
            if w.nested > w.depth {
                Some(format!(
                    "{key}: came back to its own call site {} time(s), nested, in a test, but reserves a depth \
                     of {}: write `.reserve_depth::<{}>()` on the call, or more if production goes deeper",
                    w.nested, w.depth, w.nested
                ))
            } else if w.depth > 0 && w.nested == 0 {
                Some(format!(
                    "{key}: reserves a depth of {}, but no test made it come back to its own call site: add a \
                     test where it does (with a mock callee that calls back, if the real one can't be \
                     deployed), or reserve no depth",
                    w.depth
                ))
            } else {
                None
            }
        })
        .collect()
}

/// A gas setting below the gas its item used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BelowUsage {
    /// What to tell the developer.
    pub message: String,
    /// Every run's setting was an `exact_gas`: exact means "whatever was
    /// profiled", so this is a warning only, the developer's call
    /// (`.exact_gas(0)` is how a call says its gas is the caller's to
    /// attach). Otherwise `--check` rejects it: a floor there has no effect,
    /// and an `exact_gas` written on only some paths falls back to a floor
    /// on the others.
    pub exact: bool,
}

/// Settings below the gas their item used. An exact one drew on its weight
/// share of unused gas, which a transaction attaching exactly the budget
/// doesn't leave.
pub fn settings_below_usage(observations: &[Observation]) -> Vec<BelowUsage> {
    worst(observations)
        .into_iter()
        // A call that reserves a depth is reserved by level, which counts
        // its setting (ADR 0010): what its whole recursion used isn't its
        // bound.
        .filter(|(_, worst)| worst.depth == 0)
        .filter_map(|(key, worst)| {
            let setting = worst.setting.filter(|&s| s < worst.gas)?;
            let gas = worst.gas;
            let message = if worst.exact {
                format!("{key}: `exact_gas` of {setting} is below the {gas} gas it used")
            } else if worst.any_exact {
                format!("{key}: `exact_gas` of {setting}, on some runs, is below the {gas} gas a run used")
            } else {
                format!(
                    "{key}: `reserve_gas` of {setting} is below the {gas} gas it used, so it has no effect"
                )
            };
            Some(BelowUsage { message, exact: worst.exact })
        })
        .collect()
}

/// Contract-wide receipts (`__flow_note`, `__flow_reject`, `__flow_wrap`)
/// that used more than near-flow's default for their contract's size
/// ([`costs::defaults::shared`]), which contracts whose tests never create
/// them are charged. One package's observations.
pub fn defaults_exceeded(observations: &[Observation]) -> Vec<String> {
    let default = costs::defaults::shared(code_size(observations));
    worst(observations)
        .into_iter()
        .filter(|(key, worst)| {
            matches!(key.measured, Measured::Note | Measured::Reject | Measured::Wrap) && worst.gas > default
        })
        .map(|(key, worst)| {
            format!(
                "{key} used {} gas, more than near-flow's default of {default} for a contract of its size",
                worst.gas
            )
        })
        .collect()
}

/// The commit of the compiler that built `wasm`, from a standard library
/// source path in it: `/rustc/<40 hex digits>/`.
fn rustc_commit(wasm: &[u8]) -> Option<&str> {
    const PREFIX: &[u8] = b"/rustc/";
    (0..wasm.len()).find_map(|i| {
        let commit = wasm.get(i..)?.strip_prefix(PREFIX)?.get(..41)?;
        let hex = |b: &u8| b.is_ascii_digit() || (b'a'..=b'f').contains(b);
        (commit[..40].iter().all(hex) && commit[40] == b'/')
            .then(|| std::str::from_utf8(&commit[..40]).ok())?
    })
}

/// The largest Wasm the observations loaded, in bytes.
fn code_size(observations: &[Observation]) -> Option<u64> {
    observations.iter().filter(|o| o.measured == Measured::Code).map(|o| o.gas).max()
}

/// Items before `index` that no test reached stay unprofiled.
fn set_index(v: &mut Vec<Option<u64>>, index: usize, value: u64) {
    if v.len() <= index {
        v.resize(index + 1, None);
    }
    v[index] = Some(value);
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
    /// Every observation whose settings are known was exact. One that
    /// wasn't, a path where the `exact_gas` isn't written, keeps its usage in
    /// the bound.
    exact: bool,
    /// Some observation was exact.
    any_exact: bool,
    prebuilt: bool,
    /// A call's reserved depth, its deepest nesting, and its gas per level.
    depth: u32,
    nested: u32,
    level: u64,
}

impl Worst {
    /// An exact setting exactly, when every observation had one; otherwise the
    /// worst usage plus `margin`, at least the largest setting.
    fn bound(&self, margin: Margin) -> u64 {
        match self.setting {
            Some(h) if self.exact => h,
            reserved => margin.bound(self.gas).max(reserved.unwrap_or(0)),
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
            exact: true,
            any_exact: false,
            prebuilt: false,
            depth: 0,
            nested: 0,
            level: 0,
        });
        w.gas = w.gas.max(o.gas);
        w.depth = w.depth.max(o.depth);
        w.nested = w.nested.max(o.nested);
        w.level = w.level.max(o.level);
        w.setting = w.setting.max(o.setting);
        if !o.settings_unknown {
            w.exact &= o.exact;
        }
        w.any_exact |= o.exact;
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
    /// The flow's name.
    pub flow: String,
    /// The step's number; 0 is the entry receipt.
    pub step: u16,
    /// What was measured.
    pub measured: Measured,
    /// The gas used.
    pub gas: u64,
    /// The step's layout hash (on [`Measured::Receipt`] only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<String>,
    /// The gas its settings asked for, if any: a floor or an exact setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setting: Option<u64>,
    /// `setting` is exact: the bound is exactly it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exact: bool,
    /// A call built with near-sdk's builder.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prebuilt: bool,
    /// A receipt that panicked before logging what its settings asked for:
    /// it neither has nor lacks an exact setting.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub settings_unknown: bool,
    /// An awaited call's `.reserve_depth::<N>()`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub depth: u32,
    /// How many times an awaited call came back to its own call site,
    /// nested, among its receipts.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub nested: u32,
    /// The gas the call's first level burnt outside the flow's own receipts
    /// (see [`StepGas::levels`]).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub level: u64,
}

fn is_zero<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

/// What an [`Observation`] measured.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Measured {
    /// The step's own receipt.
    Receipt,
    /// The flow's finalize receipt.
    Finalize,
    /// An awaited call, with every receipt it causes.
    Call {
        /// Its position among the step's awaited calls.
        index: usize,
    },
    /// A detached call, with every receipt it causes.
    Detached {
        /// Its position among the step's detached calls.
        index: usize,
    },
    /// The call the step forwards to, with every receipt it causes.
    Forward,
    /// The deployed Wasm's size in bytes (in `gas`).
    Code,
    /// A `__flow_note` receipt, any flow's (`flow` is empty).
    Note,
    /// A `__flow_reject` receipt, any flow's (`flow` is empty).
    Reject,
    /// A `__flow_wrap` receipt, any flow's (`flow` is empty).
    Wrap,
}

/// One tag line: `near-flow-profile: <package> <flow> <kind> <step>
/// [<key>=<value>]...`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    /// The contract crate's package name.
    pub package: String,
    /// The flow's name (empty for the contract-wide receipts).
    pub flow: String,
    /// What the line reports.
    pub kind: TagKind,
    /// The step's number.
    pub step: u16,
    fields: HashMap<String, String>,
}

/// What a [`Tag`] line reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagKind {
    /// The entry receipt began: `layout`.
    Entry,
    /// A resume receipt began: `layout`.
    Resume,
    /// The finalize receipt began.
    Finalize,
    /// What a step's receipt created, in order: `detached` calls, then either
    /// `calls` awaited calls (resuming into step `next`) or a `forward`ed
    /// call. Also `prebuilt` (indices into the calls), `forward_prebuilt`,
    /// what the receipt's own `reserve_gas!`s or `exact_gas!`s ask (`setting`,
    /// `exact`), and per item what its settings ask, `call_settings`,
    /// `detached_settings`, `forward_setting` (0: nothing), and which are
    /// exact settings, `call_exact`, `detached_exact` (indices), `forward_exact`.
    Schedule,
    /// A `__flow_note` receipt began.
    Note,
    /// A `__flow_reject` receipt began.
    Reject,
    /// A `__flow_wrap` receipt began.
    Wrap,
}

impl Tag {
    /// Reads a tag line, or `None` if `line` isn't one.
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

/// What an item's settings ask for, as logged: a floor of 0 is no floor, but
/// an `exact_gas` of 0 is a setting like any other.
fn setting(value: u64, exact: bool) -> Option<u64> {
    (exact || value != 0).then_some(value)
}

/// One receipt's execution outcome, as far as profiling needs it.
#[derive(Clone, Debug)]
pub struct Receipt {
    /// The receipt's id.
    pub id: String,
    /// The lines it logged.
    pub logs: Vec<String>,
    /// Receipts this one created, in creation order.
    pub children: Vec<String>,
    /// The gas it burnt.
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

/// Measures every generated receipt among one transaction's receipts. The
/// contract-wide ones are their creator's contract's.
pub fn observe(receipts: &[Receipt]) -> Vec<Observation> {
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
        // A receipt runs at most one flow: its step's own schedule tag, if
        // it got that far.
        let end = tags.iter().find(|t| t.kind == TagKind::Schedule);
        for tag in &tags {
            let observation = |step: u16, measured: Measured, gas: u64| Observation {
                package: tag.package.clone(),
                flow: tag.flow.clone(),
                step,
                measured,
                gas,
                layout: None,
                setting: None,
                exact: false,
                prebuilt: false,
                settings_unknown: false,
                depth: 0,
                nested: 0,
                level: 0,
            };
            match tag.kind {
                TagKind::Entry | TagKind::Resume => {
                    // The receipt's own settings are known when it ends, on
                    // its own schedule tag. A receipt that panicked first has
                    // none: its settings are unknown, not absent.
                    let exact = end.is_some_and(|t| t.number("exact") == 1);
                    out.push(Observation {
                        layout: tag.get("layout").map(str::to_owned),
                        setting: end.and_then(|t| setting(t.number("setting"), exact)),
                        exact,
                        settings_unknown: end.is_none(),
                        ..observation(tag.step, Measured::Receipt, r.code())
                    })
                }
                TagKind::Finalize => out.push(observation(tag.step, Measured::Finalize, r.code())),
                TagKind::Note | TagKind::Reject | TagKind::Wrap => {
                    let Some(package) = parent_package.get(r.id.as_str()).cloned() else { continue };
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
                    let detached_exact = tag.numbers("detached_exact");
                    for index in 0..tag.number("detached") as usize {
                        let Some(child) = children.next() else { break };
                        let exact = detached_exact.contains(&(index as u64));
                        out.push(Observation {
                            setting: setting(detached_settings.get(index).copied().unwrap_or(0), exact),
                            exact,
                            ..observation(tag.step, Measured::Detached { index }, subtree(child))
                        });
                    }
                    if tag.number("forward") == 1 {
                        if let Some(child) = children.next() {
                            let exact = tag.number("forward_exact") == 1;
                            out.push(Observation {
                                setting: setting(tag.number("forward_setting"), exact),
                                exact,
                                prebuilt: tag.number("forward_prebuilt") == 1,
                                ..observation(tag.step, Measured::Forward, subtree(child))
                            });
                        }
                        continue;
                    }
                    let next = tag.number("next") as u16;
                    let prebuilt = tag.numbers("prebuilt");
                    let call_settings = tag.numbers("call_settings");
                    let call_exact = tag.numbers("call_exact");
                    let call_depths = tag.numbers("call_depths");
                    for index in 0..tag.number("calls") as usize {
                        let Some(child) = children.next() else { break };
                        let exact = call_exact.contains(&(index as u64));
                        let site = Site { package: &tag.package, flow: &tag.flow, next, index };
                        let depth = call_depths.get(index).copied().unwrap_or(0) as u32;
                        let floor = call_settings.get(index).copied().unwrap_or(0);
                        out.push(Observation {
                            setting: setting(floor, exact),
                            exact,
                            prebuilt: prebuilt.contains(&(index as u64)),
                            depth,
                            nested: site.nested(&by_id, child),
                            // Only a call that reserves a depth has levels.
                            level: if depth > 0 { site.level(&by_id, child, floor) } else { 0 },
                            ..observation(next, Measured::Call { index }, subtree(child))
                        });
                    }
                }
            }
        }
    }
    out
}

/// An awaited call's site: the call at `index` of the `.await` into step
/// `next` of `flow`, in `package`'s contract (ADR 0010).
struct Site<'a> {
    package: &'a str,
    flow: &'a str,
    next: u16,
    index: usize,
}

impl Site<'_> {
    /// The call `r` makes from this site, if `r` is a receipt of this flow
    /// whose step awaits into `next`.
    fn call_in<'r>(&self, by_id: &HashMap<&str, &'r Receipt>, r: &'r Receipt) -> Option<&'r str> {
        let tag = r.logs.iter().filter_map(|l| Tag::parse(l)).find(|t| {
            t.kind == TagKind::Schedule
                && t.package == self.package
                && t.flow == self.flow
                && t.number("forward") != 1
                && t.number("next") == u64::from(self.next)
        })?;
        if self.index as u64 >= tag.number("calls") {
            return None;
        }
        let mut children = r.children.iter().filter(|c| by_id.get(c.as_str()).is_some_and(|c| !c.refund));
        children.nth(tag.number("detached") as usize + self.index).map(String::as_str)
    }

    /// Whether `r` is one of this flow's own receipts.
    fn owns(&self, r: &Receipt) -> bool {
        r.logs.iter().filter_map(|l| Tag::parse(l)).any(|t| {
            t.package == self.package
                && t.flow == self.flow
                && matches!(t.kind, TagKind::Entry | TagKind::Resume | TagKind::Finalize | TagKind::Schedule)
        })
    }

    /// How many times the call made from this site, whose receipt is
    /// `call`, came back to the site, nested, at most: through any number
    /// of receipts and contracts.
    fn nested(&self, by_id: &HashMap<&str, &Receipt>, call: &str) -> u32 {
        let mut deepest = 0;
        let mut stack = vec![call];
        while let Some(id) = stack.pop() {
            let Some(r) = by_id.get(id).filter(|r| !r.refund) else { continue };
            let again = self.call_in(by_id, r);
            if let Some(again) = again {
                deepest = deepest.max(1 + self.nested(by_id, again));
            }
            stack.extend(r.children.iter().map(String::as_str).filter(|c| Some(*c) != again));
        }
        deepest
    }

    /// What a level of the call needs beyond this flow's minimum: the gas
    /// its receipts burnt outside this flow's own receipts (and so outside
    /// the nested levels, which only this flow's receipts create), or the
    /// call's `floor`, the callee's stated need, if larger. A receipt of
    /// this flow that another contract's receipt created is charged its own
    /// execution fee, which that receipt prepaid; the call's own is
    /// prepaid by this flow. A call straight back into this flow needs
    /// nothing more: its callee is the minimum.
    fn level(&self, by_id: &HashMap<&str, &Receipt>, call: &str, floor: u64) -> u64 {
        let Some(first) = by_id.get(call) else { return 0 };
        if self.owns(first) {
            return 0;
        }
        let mut total = 0u64;
        let mut stack = vec![call];
        while let Some(id) = stack.pop() {
            let Some(r) = by_id.get(id).filter(|r| !r.refund) else { continue };
            if self.owns(r) {
                total = total.saturating_add(r.own_fee());
                continue;
            }
            total = total.saturating_add(r.gas_burnt);
            stack.extend(r.children.iter().map(String::as_str));
        }
        total.saturating_sub(first.own_fee()).max(floor)
    }
}

use near_flow_gas::costs;

#[cfg(feature = "sandbox")]
mod sandbox;
#[cfg(feature = "sandbox")]
pub use sandbox::{sandbox, Build, Sandbox};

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
    read_lines(path)
}

/// Every value in a file of JSON lines; none if there is no file.
pub fn read_lines<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> std::io::Result<Vec<T>> {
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
            exact: false,
            prebuilt: false,
            settings_unknown: false,
            depth: 0,
            nested: 0,
            level: 0,
        }
    }

    /// A call that comes back to its own site through another contract:
    /// A's flow `f` calls X, X calls A's `f` again, which calls X again, and
    /// that X stops. The nesting is counted through X, and the level is X's
    /// gas: `f`'s own receipts, and the levels below them, are left out.
    #[test]
    fn observes_a_call_that_comes_back_through_another_contract() {
        let schedule =
            "near-flow-profile: pkg f schedule 0 setting=0 exact=0 detached=0 next=1 calls=1 call_depths=3";
        let receipts = vec![
            // f's entry -> [call X(2), resume(9)]
            receipt(1, &["near-flow-profile: pkg f entry 0 layout=00000000000000aa", schedule], &[2, 9], 10),
            // X, the first level -> f's entry again(3)
            receipt(2, &[], &[3], 100),
            receipt(3, &["near-flow-profile: pkg f entry 0 layout=00000000000000aa", schedule], &[4, 8], 10),
            // X, the second level -> a helper(5)
            receipt(4, &[], &[5], 200),
            receipt(5, &[], &[], 7),
            receipt(8, &["near-flow-profile: pkg f resume 1 layout=00000000000000bb"], &[], 1),
            receipt(9, &["near-flow-profile: pkg f resume 1 layout=00000000000000bb"], &[], 1),
        ];
        let calls: Vec<Observation> =
            observe(&receipts).into_iter().filter(|o| o.measured == (Measured::Call { index: 0 })).collect();
        // The outer call: one nested return, and X's 100 at its first level.
        assert_eq!((calls[0].depth, calls[0].nested, calls[0].level), (3, 1, 100));
        // The nested call: no deeper, and X's 200 + 7.
        assert_eq!((calls[1].depth, calls[1].nested, calls[1].level), (3, 0, 207));
        let problems = depth_problems(&calls);
        assert!(problems.is_empty(), "{problems:?}");

        // Reserving no depth, a call that comes back is a problem; reserving
        // one no test reaches is a gap.
        let mut none = calls.clone();
        none.iter_mut().for_each(|o| o.depth = 0);
        assert!(depth_problems(&none)[0].contains("reserves a depth of 0"), "{:?}", depth_problems(&none));
        let mut never = calls;
        never.iter_mut().for_each(|o| o.nested = 0);
        assert!(
            depth_problems(&never)[0].contains("no test made it come back"),
            "{:?}",
            depth_problems(&never)
        );
    }

    /// A level is at least the call's floor, the callee's stated need;
    /// except when the call goes straight back into the flow, whose
    /// minimum is that need.
    #[test]
    fn a_level_is_at_least_the_callee_floor_unless_it_is_the_flow_itself() {
        let schedule = "near-flow-profile: pkg f schedule 0 setting=0 exact=0 detached=0 next=1 calls=1 \
                        call_settings=500 call_depths=1";
        let entry = "near-flow-profile: pkg f entry 0 layout=00000000000000aa";
        let level = |receipts: &[Receipt]| {
            observe(receipts).into_iter().find(|o| o.measured == (Measured::Call { index: 0 })).unwrap().level
        };
        // Through X, which burns 100: its floor, 500.
        let through_x = [
            receipt(1, &[entry, schedule], &[2], 10),
            receipt(2, &[], &[3], 100),
            receipt(3, &[entry], &[], 10),
        ];
        assert_eq!(level(&through_x), 500);
        // Straight back: nothing beyond the minimum.
        let direct = [receipt(1, &[entry, schedule], &[2], 10), receipt(2, &[entry], &[], 10)];
        assert_eq!(level(&direct), 0);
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
                    "near-flow-profile: pkg f schedule 0 setting=7 exact=0 next=1 calls=2 prebuilt=1 detached=1 forward=0 call_settings=0,9 call_exact=1 detached_settings=0 detached_exact=",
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
        call_b.exact = true;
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
        let got = observe(&receipts);
        let gas = |m: Measured| got.iter().find(|o| o.measured == m).map(|o| (o.package.as_str(), o.gas));
        // What it spent (700), less creating receipts (200); its own fee isn't its gas.
        assert_eq!(gas(Measured::Receipt), Some(("pkg", 500)));
        // The call and its child burn 1200, of which 800 is the call's own fee.
        assert_eq!(gas(Measured::Call { index: 0 }), Some(("pkg", 400)));
        assert_eq!(gas(Measured::Note), Some(("pkg", 40)), "its creator names the contract");
        assert!(observe(&receipts[4..]).is_empty());
    }

    #[test]
    fn contract_wide_receipts_have_one_bound() {
        let mut lock = Lockfile::new();
        lock.apply(
            &[obs("", 0, Measured::Reject, 10), obs("", 0, Measured::Reject, 30)],
            Margin { percent: 0, min: 5 },
        );
        assert_eq!((lock.reject, lock.note), (Some(35), None));
        assert!(lock.violations(&[obs("", 0, Measured::Note, 1)])[0].contains("`__flow_note`"));
        assert_eq!(Lockfile::parse(&lock.render()).unwrap(), lock);
    }

    /// `.exact_gas(0)`: the call gets only its weight share of unused gas.
    /// Its setting is kept, and its bound is 0, a bound like any other.
    #[test]
    fn an_exact_setting_of_0_is_a_bound_of_0() {
        let receipts = vec![
            receipt(
                1,
                &[
                    "near-flow-profile: pkg f entry 0 layout=00000000000000aa",
                    "near-flow-profile: pkg f schedule 0 setting=0 exact=0 next=1 calls=2 prebuilt= detached=0 forward=0 call_settings=0,0 call_exact=1 detached_settings= detached_exact=",
                ],
                &[2, 3],
                10,
            ),
            receipt(2, &[], &[], 20),
            receipt(3, &[], &[], 17_000),
        ];
        let got = observe(&receipts);
        let call = |index| got.iter().find(|o| o.measured == Measured::Call { index }).unwrap();
        assert_eq!((call(0).setting, call(0).exact), (None, false), "a floor of 0 is no floor");
        assert_eq!((call(1).setting, call(1).exact), (Some(0), true));

        let mut lock = Lockfile::new();
        lock.apply(&got, Margin { percent: 20, min: 0 });
        assert_eq!(lock.step("f", 1).unwrap().calls, vec![Some(24), Some(0)]);
        assert!(lock.violations(&got).is_empty(), "{:?}", lock.violations(&got));
        let low = settings_below_usage(&got);
        assert!(low.len() == 1 && low[0].exact, "{low:?}");
        assert!(low[0].message.contains("`exact_gas` of 0 is below the 17000 gas"), "{low:?}");
    }

    /// TOML has no null: a call no test reached is written `"unprofiled"`,
    /// and 0 stays a bound.
    #[test]
    fn unprofiled_items_are_written_by_name() {
        let mut lock = Lockfile::new();
        let step = lock.flows.entry("f".into()).or_default().steps.entry("1".into()).or_default();
        step.calls = vec![None, Some(0), Some(5)];
        step.detached = vec![Some(0), None];
        let text = lock.render();
        assert!(text.contains(r#"calls = ["unprofiled", 0, 5]"#), "{text}");
        assert!(text.contains(r#"detached = [0, "unprofiled"]"#), "{text}");
        assert_eq!(Lockfile::parse(&text).unwrap(), lock);
        let bad = text.replace("\"unprofiled\", 0", "\"none\", 0");
        let err = Lockfile::parse(&bad).unwrap_err().to_string();
        assert!(err.contains(r#"expected a bound or "unprofiled", got "none""#), "{err}");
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
            Margin { percent: 20, min: 0 },
        );
        assert_eq!(lock.step("f", 0).unwrap().receipt, Some(240));
        let step = lock.step("f", 1).unwrap();
        assert_eq!(step.calls, vec![None, Some(12)]);
        assert_eq!(step.prebuilt, vec![1]);
        assert_eq!(step.receipt, Some(9));
        assert_eq!(step.layout.as_deref(), Some("01"));
        assert_eq!(Lockfile::parse(&lock.render()).unwrap(), lock);

        // A new layout drops the step's old bounds.
        receipt.layout = Some("02".into());
        lock.apply(&[receipt], Margin { percent: 0, min: 0 });
        let step = lock.step("f", 1).unwrap();
        assert!(step.calls.is_empty());
        assert_eq!((step.layout.as_deref(), step.receipt), (Some("02"), Some(7)));
    }

    /// Settings observed at run time are part of the bound: a floor or
    /// near-sdk's static gas raises it, an exact setting sets it.
    #[test]
    fn settings_raise_or_set_bounds() {
        let mut lock = Lockfile::new();
        let mut reserved = obs("f", 1, Measured::Call { index: 0 }, 10);
        reserved.setting = Some(50);
        let mut exact = obs("f", 1, Measured::Call { index: 1 }, 10);
        exact.setting = Some(5);
        exact.exact = true;
        let mut low_reserve = obs("f", 1, Measured::Call { index: 2 }, 10);
        low_reserve.setting = Some(3);
        lock.apply(&[reserved, exact.clone(), low_reserve], Margin { percent: 20, min: 0 });
        assert_eq!(lock.step("f", 1).unwrap().calls, vec![Some(50), Some(5), Some(12)]);
        let low = settings_below_usage(&[exact]);
        assert!(
            low[0].exact && low[0].message.contains("`exact_gas` of 5 is below the 10 gas it used"),
            "{low:?}"
        );
    }

    /// An exact setting sets a bound only when every run had it: a run without
    /// one, on a path where it isn't written, keeps its usage in the bound.
    #[test]
    fn an_exact_setting_on_some_runs_is_a_floor() {
        let mut exact = obs("f", 1, Measured::Call { index: 0 }, 4);
        exact.setting = Some(5);
        exact.exact = true;
        let mut lock = Lockfile::new();
        lock.apply(&[exact, obs("f", 1, Measured::Call { index: 0 }, 20)], Margin { percent: 0, min: 0 });
        assert_eq!(lock.step("f", 1).unwrap().calls, vec![Some(20)]);
    }

    /// A receipt that panicked before logging its settings neither has nor
    /// lacks its step's `exact_gas!`: the setting stays exact.
    #[test]
    fn a_panicked_receipt_keeps_its_steps_exact_gas() {
        let receipts = vec![
            receipt(
                1,
                &[
                    "near-flow-profile: pkg f resume 1 layout=00000000000000aa",
                    "near-flow-profile: pkg f schedule 1 setting=3 exact=1 detached=0 forward=0",
                ],
                &[],
                2,
            ),
            receipt(2, &["near-flow-profile: pkg f resume 1 layout=00000000000000aa"], &[], 10),
        ];
        let mut lock = Lockfile::new();
        lock.apply(&observe(&receipts), Margin { percent: 20, min: 0 });
        assert_eq!(lock.step("f", 1).unwrap().receipt, Some(3));
    }

    /// A failed run may stop before an item's worst path: its observations
    /// raise bounds, never lower them.
    #[test]
    fn a_failed_run_only_raises_bounds() {
        let margin = Margin { percent: 0, min: 0 };
        let mut lock = Lockfile::new();
        lock.apply(&[obs("f", 1, Measured::Receipt, 40), obs("f", 1, Measured::Finalize, 10)], margin);
        lock.raise(&[obs("f", 1, Measured::Receipt, 15), obs("f", 1, Measured::Finalize, 12)], margin);
        let step = lock.step("f", 1).unwrap();
        assert_eq!((step.receipt, step.finalize), (Some(40), Some(12)));
    }

    /// `--check` fails on a setting its bound doesn't cover, which would
    /// panic in production, and on an exact setting the bound no longer matches.
    #[test]
    fn violations_report_settings_over_their_bound() {
        let margin = Margin { percent: 0, min: 0 };
        let mut lock = Lockfile::new();
        lock.apply(&[obs("f", 1, Measured::Call { index: 0 }, 10)], margin);
        let mut raised = obs("f", 1, Measured::Call { index: 0 }, 10);
        raised.setting = Some(50);
        let v = lock.violations(&[raised]);
        assert!(v.len() == 1 && v[0].contains("`reserve_gas` of 50 gas, but its bound is 10"), "{v:?}");
        let mut lowered = obs("f", 1, Measured::Call { index: 0 }, 5);
        lowered.setting = Some(8);
        lowered.exact = true;
        let v = lock.violations(&[lowered]);
        assert!(v.len() == 1 && v[0].contains("`exact_gas` of 8 gas"), "{v:?}");
    }

    #[test]
    fn the_margin_has_a_minimum() {
        let m = Margin { percent: 20, min: 1_000 };
        assert_eq!(m.bound(2_000), 3_000, "20% of 2000 is below the minimum");
        assert_eq!(m.bound(10_000), 12_000);
    }

    #[test]
    fn the_shared_receipts_default_scales_with_the_code() {
        use crate::costs::fees::{CONTRACT_LOADING_BASE, CONTRACT_LOADING_BYTE, MAX_CONTRACT_SIZE};
        use costs::defaults::{shared, SHARED_CODE};
        assert_eq!(shared(Some(1000)), SHARED_CODE + CONTRACT_LOADING_BASE + 1000 * CONTRACT_LOADING_BYTE);
        // Unknown: the largest contract the protocol allows.
        assert_eq!(shared(None), shared(Some(MAX_CONTRACT_SIZE)));
    }

    #[test]
    fn shared_receipts_above_their_default_are_near_flows_to_fix() {
        let default = costs::defaults::shared(Some(1000));
        let code = obs("", 0, Measured::Code, 1000);
        assert!(defaults_exceeded(&[code.clone(), obs("", 0, Measured::Note, default)]).is_empty());
        let over = defaults_exceeded(&[code, obs("", 0, Measured::Reject, default + 1)]);
        assert_eq!(over.len(), 1);
        assert!(over[0].contains("more than near-flow's default"), "{}", over[0]);
        // Without a recorded size, the default is for the largest contract.
        assert!(defaults_exceeded(&[obs("", 0, Measured::Wrap, default + 1)]).is_empty());
    }

    #[test]
    fn the_profiled_code_size_is_recorded_and_checked() {
        let mut lock = Lockfile::new();
        lock.apply(
            &[obs("", 0, Measured::Code, 900), obs("", 0, Measured::Code, 1000)],
            Margin { percent: DEFAULT_MARGIN_PERCENT, min: DEFAULT_MIN_MARGIN },
        );
        assert_eq!(lock.code_size, Some(1000));
        assert!(lock.flows.is_empty());
        assert_eq!(lock.code_violation(1000), None);
        assert!(lock.code_violation(1001).unwrap().contains("larger than the 1000 bytes profiled"));
    }

    /// Only the shape of a step decides whether the build's code changes.
    #[test]
    fn a_new_call_or_layout_reshapes_and_new_numbers_do_not() {
        let step = |calls: Vec<Option<u64>>, layout: &str| StepGas {
            layout: Some(layout.to_owned()),
            calls,
            ..Default::default()
        };
        let lock = |s: StepGas| {
            let mut lock = Lockfile::new();
            lock.flows.entry("f".to_owned()).or_default().steps.insert("1".to_owned(), s);
            lock
        };
        let before = lock(step(vec![Some(10)], "a"));
        assert!(!lock(step(vec![Some(20)], "a")).reshapes(Some(&before)), "numbers only");
        assert!(lock(step(vec![Some(10), None], "a")).reshapes(Some(&before)), "a second call");
        assert!(lock(step(vec![Some(10)], "b")).reshapes(Some(&before)), "other code");
        assert!(lock(step(vec![Some(10)], "a")).reshapes(None), "a first lockfile");
        assert!(!lock(step(vec![], "a")).reshapes(None), "a step with no calls has the empty shape");
    }

    /// A release built by another compiler than the profiled one fails.
    #[test]
    fn the_release_compiler_is_checked() {
        let lock = Lockfile {
            rustc_version: Some("rustc 1.95.0 (59807616e 2026-04-14)".to_owned()),
            ..Lockfile::new()
        };
        let path = |commit: &str| format!("\0x/rustc/{commit}/library/core/src/fmt.rs\0").into_bytes();
        assert_eq!(lock.compiler_violation(&path(&format!("59807616e{}", "0".repeat(31)))), None);
        let other = lock.compiler_violation(&path(&format!("58cf8f9c3{}", "1".repeat(31)))).unwrap();
        assert!(other.contains("commit 58cf8f9c3") && other.contains("rustc 1.95.0"), "{other}");
        // Nothing to compare: no path, or no commit recorded.
        assert_eq!(lock.compiler_violation(b"/rustc/short/"), None);
        let local = Lockfile { rustc_version: Some("rustc 1.95.0-dev".to_owned()), ..Lockfile::new() };
        assert_eq!(local.compiler_violation(&path(&"a".repeat(40))), None);
    }

    /// The build tools' versions are written and read back.
    #[test]
    fn the_build_tools_round_trip() {
        let lock = Lockfile {
            cargo_near_version: Some("cargo-near-near 0.24.0".to_owned()),
            rustc_version: Some("rustc 1.95.0 (59807616e 2026-01-01)".to_owned()),
            ..Lockfile::new()
        };
        assert!(lock.render().contains("cargo_near_version = \"cargo-near-near 0.24.0\""));
        assert!(lock.render().contains("rustc_version = \"rustc 1.95.0 (59807616e 2026-01-01)\""));
        assert_eq!(Lockfile::parse(&lock.render()).unwrap(), lock);
    }

    /// `--check` fails on a profiled Wasm larger than `code_size`, which
    /// would understate the contract-wide receipts' defaults.
    #[test]
    fn violations_report_a_larger_code_size() {
        let mut lock = Lockfile::new();
        lock.apply(&[obs("", 0, Measured::Code, 1000)], Margin { percent: 0, min: 0 });
        let v = lock.violations(&[obs("", 0, Measured::Code, 1001)]);
        assert!(v.len() == 1 && v[0].contains("1001 bytes, larger than the 1000 bytes recorded"), "{v:?}");
        assert!(lock.violations(&[obs("", 0, Measured::Code, 999)]).is_empty());
        let v = Lockfile::new().violations(&[obs("", 0, Measured::Code, 1)]);
        assert!(v.len() == 1 && v[0].contains("records no profiled Wasm size"), "{v:?}");
    }

    #[test]
    fn violations_report_overruns_and_missing_bounds() {
        let mut lock = Lockfile::new();
        lock.apply(&[obs("f", 1, Measured::Receipt, 100)], Margin { percent: 0, min: 0 });
        let v = lock.violations(&[obs("f", 1, Measured::Receipt, 101), obs("f", 1, Measured::Finalize, 1)]);
        assert_eq!(v.len(), 2, "{v:?}");
        assert!(v[0].contains("over its bound of 100"), "{}", v[0]);
        assert!(v[1].contains("no bound"), "{}", v[1]);
        assert!(lock.violations(&[obs("f", 1, Measured::Receipt, 100)]).is_empty());
    }

    #[test]
    fn weak_floors_are_those_below_measured_usage() {
        let mut low = obs("f", 1, Measured::Call { index: 0 }, 50);
        low.setting = Some(40);
        let mut high = obs("f", 2, Measured::Receipt, 50);
        high.setting = Some(60);
        let weak = settings_below_usage(&[low, high]);
        assert!(weak.len() == 1 && !weak[0].exact, "{weak:?}");
        assert!(
            weak[0].message.contains("step 1 call 0: `reserve_gas` of 40 is below the 50 gas it used"),
            "{weak:?}"
        );
    }

    #[test]
    fn rejects_other_versions() {
        // Version 3 wrote 0 for an unprofiled call, which now reads as a bound.
        let old = Lockfile::parse("version = 3\n[flows.f.steps.1]\ncalls = [0]\n").unwrap_err();
        assert!(old.is_other_version(), "{old}");
        assert!(Lockfile::parse(&format!("version = {VERSION}\n")).is_ok());
        let unreadable = Lockfile::parse(&format!("version = {VERSION}\nflows = 1\n")).unwrap_err();
        assert!(!unreadable.is_other_version(), "{unreadable}");
        let newer = Lockfile::parse(&format!("version = {}\n", VERSION + 1)).unwrap_err();
        assert!(!newer.is_other_version(), "{newer}");
    }
}
