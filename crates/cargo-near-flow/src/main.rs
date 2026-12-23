//! `cargo near-flow profile`: runs a workspace's sandbox tests with gas
//! profiling on and writes each contract crate's `flow-gas.lock`.
//! `cargo near-flow check-wasm`: fails when a release Wasm is larger than the
//! one profiled, or was built by another Rust compiler.
//! `cargo near-flow budget`: runs a workspace's tests and shows what each
//! flow's budget is made of.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use clap::{Parser, Subcommand};
use near_flow_profile::{
    Loaded, Lockfile, Margin, Observation, DEFAULT_MARGIN_PERCENT, DEFAULT_MIN_MARGIN, FILE_NAME, OUT_ENV,
};

const TGAS: f64 = 1e12;
use serde::Deserialize;

#[derive(Parser)]
#[command(name = "cargo", bin_name = "cargo")]
enum Cargo {
    #[command(subcommand)]
    NearFlow(NearFlow),
}

/// Gas profiling for near-flow contracts.
#[derive(Subcommand)]
#[command(version)]
enum NearFlow {
    /// Runs `cargo test` with gas profiling on, then writes the worst gas
    /// observed for each flow step, plus a margin, to flow-gas.lock beside each
    /// profiled contract crate's Cargo.toml.
    ///
    /// Sandbox tests must run in `near_flow_profile::sandbox` and deploy
    /// their contracts with its `deploy`, which builds them with near-flow's
    /// `profile` feature.
    Profile(Args),
    /// Fails if a release Wasm is larger than the one its crate's
    /// flow-gas.lock was profiled with (contract loading is charged per
    /// byte), without running any test: a release gate.
    CheckWasm {
        /// Release Wasm files, each named after its crate (`my_contract.wasm`).
        #[arg(required = true, value_name = "PATH")]
        wasm: Vec<PathBuf>,
    },
    /// Runs `cargo test` and shows what each flow's budget is made of: every
    /// receipt on its most expensive path, its finalizer, its calls, the fees
    /// for creating receipts, and the sizes it charges.
    ///
    /// Budgets are recorded by flow entries that run natively: unit tests
    /// that start flows with `FlowTester` or call their methods. Of a flow's
    /// runs, the largest budget is shown. Without a flow, lists each flow's.
    Budget(BudgetArgs),
}

#[derive(clap::Args)]
struct BudgetArgs {
    /// Runs only this package's tests (`cargo test --package`); the list has
    /// every flow they started, whichever package defines it.
    #[arg(short, long, value_name = "SPEC")]
    package: Option<String>,
    /// The flow to break down.
    flow: Option<String>,
    /// Arguments for `cargo test`, after `--`.
    #[arg(last = true, value_name = "CARGO_TEST_ARGS")]
    test_args: Vec<String>,
}

#[derive(clap::Args)]
struct Args {
    /// Don't write: fail if a measured contract's lockfile was profiled with
    /// another cargo-near or rustc than the installed ones (even if the tests
    /// fail), if
    /// any observation exceeds its locked bound or has none, if the profiled
    /// Wasm is larger than the recorded one, if a gas setting is above its
    /// bound or an exact setting no longer equals it, or if a setting is below
    /// the gas used (for CI).
    #[arg(long)]
    check: bool,
    /// Percentage added to the worst observation.
    #[arg(long, value_name = "PERCENT", default_value_t = DEFAULT_MARGIN_PERCENT)]
    margin: u64,
    /// The least margin added to any bound, in Tgas.
    #[arg(long, value_name = "TGAS", default_value_t = DEFAULT_MIN_MARGIN as f64 / TGAS)]
    min_margin: f64,
    /// Arguments for `cargo test`, after `--`.
    #[arg(last = true, value_name = "CARGO_TEST_ARGS")]
    test_args: Vec<String>,
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    target_directory: PathBuf,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    manifest_path: PathBuf,
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
}

fn cargo() -> Command {
    Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
}

fn metadata() -> Result<Metadata, String> {
    let out = cargo()
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .output()
        .map_err(|e| format!("running `cargo metadata`: {e}"))?;
    if !out.status.success() {
        return Err(format!("`cargo metadata` failed:\n{}", String::from_utf8_lossy(&out.stderr)));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("reading `cargo metadata` output: {e}"))
}

/// How many times `profile` runs the tests at most: gas settings reach the
/// budget only through the lockfile, so a setting larger than the bound it
/// replaces can fail a test that runs a flow at exactly its budget until
/// the lockfile records it.
const MAX_PASSES: usize = 3;

/// The tools that build the profiled Wasm, as their `--version` gives them:
/// another version of either can build other bytes, so another size and
/// other gas.
struct BuildTools {
    /// The installed cargo-near: the one the sandbox tests build with.
    cargo_near: String,
    /// The Rust compiler: `$RUSTC` or `rustc`, resolved in this environment,
    /// which the tests and their builds inherit (rustup passes its toolchain
    /// down in `RUSTUP_TOOLCHAIN`).
    rustc: String,
}

impl BuildTools {
    fn installed() -> Result<Self, String> {
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        Ok(BuildTools {
            cargo_near: version(cargo().args(["near", "--version"]), "`cargo near --version`").map_err(
                |e| {
                    format!(
                        "{e}; the sandbox tests build contracts with cargo-near \
                     (https://github.com/near/cargo-near#installation)"
                    )
                },
            )?,
            rustc: version(Command::new(rustc).arg("--version"), "`rustc --version`")?,
        })
    }

    /// How `lock` differs from these: each tool it records another version
    /// of, or none.
    fn differences(&self, lock: &Lockfile) -> Vec<String> {
        [
            ("cargo-near", lock.cargo_near_version.as_deref(), &self.cargo_near),
            ("rustc", lock.rustc_version.as_deref(), &self.rustc),
        ]
        .into_iter()
        .filter(|(_, recorded, installed)| *recorded != Some(installed.as_str()))
        .map(|(tool, recorded, installed)| {
            format!("{} (installed: {installed})", recorded.unwrap_or(&format!("no {tool} version")))
        })
        .collect()
    }

    /// Records these in `lock`.
    fn stamp(&self, lock: &mut Lockfile) {
        lock.cargo_near_version = Some(self.cargo_near.clone());
        lock.rustc_version = Some(self.rustc.clone());
    }
}

/// A tool's `--version` line.
fn version(command: &mut Command, what: &str) -> Result<String, String> {
    let out = command.output().map_err(|e| format!("running {what}: {e}"))?;
    if !out.status.success() {
        return Err(format!("{what} failed:\n{}", String::from_utf8_lossy(&out.stderr)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Fails if a measured contract's lockfile was profiled with other build
/// tools than the installed ones: their Wasm can differ, so comparing its
/// size and gas would only report that difference.
fn check_build_tools<'a>(
    meta: &Metadata,
    packages: impl IntoIterator<Item = &'a str>,
    tools: &BuildTools,
) -> Result<(), String> {
    let mut mismatches = Vec::new();
    for name in packages.into_iter().collect::<std::collections::BTreeSet<_>>() {
        let Some(package) = meta.packages.iter().find(|p| p.name == name) else { continue };
        let path = package.manifest_path.parent().expect("manifest has a directory").join(FILE_NAME);
        let Some(lock) = Lockfile::load(&path, false)?.lockfile() else { continue };
        for difference in tools.differences(&lock) {
            mismatches.push(format!("{}: {difference}", path.display()));
        }
    }
    if mismatches.is_empty() {
        return Ok(());
    }
    Err(format!(
        "these were profiled with other build tools, which can build other Wasm: install those, or rerun \
         without `--check` to profile with the installed ones:\n  {}",
        mismatches.join("\n  ")
    ))
}

/// Removes `package`'s own build outputs (not its dependencies'), natively
/// and in each of the sandbox runner's target directories: a build made
/// while it had no lockfile doesn't track the file (a macro can only track a
/// file that exists), so cargo would keep that build when one appears.
fn clean_builds(meta: &Metadata, package: &str) -> Result<(), String> {
    let clean = |extra: &[&str]| {
        let status = cargo()
            .args(["clean", "--quiet", "-p", package])
            .args(extra)
            .status()
            .map_err(|e| format!("running `cargo clean`: {e}"))?;
        if !status.success() {
            return Err(format!("`cargo clean -p {package}` failed"));
        }
        Ok(())
    };
    clean(&[])?;
    // `Build` puts each set of features in its own directory, for wasm.
    let sandbox = meta.target_directory.join("near-flow-sandbox").join(package);
    let Ok(dirs) = std::fs::read_dir(&sandbox) else { return Ok(()) };
    for dir in dirs {
        let dir = dir.map_err(|e| format!("{}: {e}", sandbox.display()))?.path();
        if dir.is_dir() {
            let dir = dir.to_str().ok_or_else(|| format!("{}: not UTF-8", dir.display()))?;
            clean(&["--target-dir", dir, "--target", "wasm32-unknown-unknown", "--release"])?;
        }
    }
    eprintln!("note: cleaned `{package}`'s builds, made without {FILE_NAME}, so that the next ones use it");
    Ok(())
}

fn run(args: Args) -> Result<(), String> {
    let meta = metadata()?;
    let tools = BuildTools::installed()?;
    let mut reshaped_before = false;
    for pass in 1..=MAX_PASSES {
        let Pass { tests_ok, changed, created, reshaped } = profile_pass(&args, &meta, &tools)?;
        for package in &created {
            clean_builds(&meta, package)?;
        }
        if args.check || (tests_ok && !reshaped) {
            return Ok(());
        }
        if tests_ok {
            // The measured build had the old shape. The new one is decided
            // by the code alone, so it can't change again.
            if reshaped_before {
                return Err(format!("profiling changed the shape of a flow's plan in {FILE_NAME} twice"));
            }
            reshaped_before = true;
            eprintln!("note: the new {FILE_NAME} plans other calls than the build measured; profiling it");
            continue;
        }
        if !changed {
            return Err(format!("`cargo test` failed, and profiling changed no {FILE_NAME}"));
        }
        if pass < MAX_PASSES {
            eprintln!(
                "note: `cargo test` failed with bounds that changed; running it again with the new ones"
            );
        }
    }
    Err(format!("`cargo test` still fails after {MAX_PASSES} profiling passes"))
}

/// What one profiling pass did.
struct Pass {
    tests_ok: bool,
    /// Whether any lockfile changed.
    changed: bool,
    /// Packages whose lockfile it created.
    created: Vec<String>,
    /// Whether a lockfile's new plan generates other code than the measured
    /// build's (`Lockfile::reshapes`): only then can measuring again change it.
    reshaped: bool,
}

/// Runs the tests once and applies what they observed, even when they fail:
/// a failed receipt's logs still say what its settings asked for. A failed
/// run may have stopped before an item's worst path, so then bounds only
/// rise.
fn profile_pass(args: &Args, meta: &Metadata, tools: &BuildTools) -> Result<Pass, String> {
    let file = fresh_out(meta, "near-flow-profile", "observations")?;
    let out = &file.0;

    let status = cargo()
        .arg("test")
        .args(&args.test_args)
        .env(OUT_ENV, out)
        .status()
        .map_err(|e| format!("running `cargo test`: {e}"))?;
    let tests_ok = status.success();

    let observations = near_flow_profile::read(out).map_err(|e| format!("{}: {e}", out.display()))?;
    if args.check {
        // Before the tests' outcome: other build tools can fail them too.
        check_build_tools(meta, observations.iter().map(|o| o.package.as_str()), tools)?;
        if !tests_ok {
            return Err("`cargo test` failed".to_owned());
        }
    }
    if observations.is_empty() {
        if !tests_ok {
            return Err(format!("`cargo test` failed; no {FILE_NAME} was changed"));
        }
        return Err("no gas was recorded. Run the sandbox tests in `near_flow_profile::sandbox`, and \
                    deploy the contracts under test with its `deploy`."
            .to_owned());
    }
    let mut by_package: BTreeMap<&str, Vec<Observation>> = BTreeMap::new();
    for o in &observations {
        by_package.entry(&o.package).or_default().push(o.clone());
    }

    let mut violations = Vec::new();
    let mut defaults_exceeded = Vec::new();
    let mut changed = false;
    let mut reshaped = false;
    let mut created_any = Vec::new();
    for (package, observations) in by_package {
        let Some(manifest) = meta.packages.iter().find(|p| p.name == package).map(|p| &p.manifest_path)
        else {
            eprintln!("warning: `{package}` is not a member of this workspace; skipping its observations");
            continue;
        };
        let path = manifest.parent().expect("manifest has a directory").join(FILE_NAME);
        let loaded = Lockfile::load(&path, !args.check)?;
        if loaded == Loaded::Replaced {
            eprintln!("note: {}: replacing a lockfile of an older format version", path.display());
        }
        // A lockfile of another version, replaced, is tracked already.
        let created = loaded == Loaded::Missing;
        let existing = loaded.lockfile();
        // A contract without flows only had its size recorded.
        if existing.is_none() && observations.iter().all(|o| o.measured == near_flow_profile::Measured::Code)
        {
            continue;
        }
        defaults_exceeded.extend(
            near_flow_profile::defaults_exceeded(&observations)
                .into_iter()
                .map(|v| format!("{package}: {v}")),
        );
        // Tests that contradict a call's reserved depth: profiling again
        // can't fix them. A failed run may have stopped before a call came
        // back, so only a passing one can show one never does.
        if tests_ok {
            violations.extend(
                near_flow_profile::depth_problems(&observations)
                    .into_iter()
                    .map(|v| format!("{package}: {v}")),
            );
        }
        // `--check` rejects a setting below its usage unless it's exact.
        for low in near_flow_profile::settings_below_usage(&observations) {
            if args.check && !low.exact {
                violations.push(format!("{package}: {}", low.message));
            } else if tests_ok {
                eprintln!("warning: {package}: {}", low.message);
            }
        }
        if args.check {
            let lock = existing.unwrap_or_else(Lockfile::new);
            violations.extend(lock.violations(&observations).into_iter().map(|v| format!("{package}: {v}")));
            continue;
        }
        let mut lock = existing.clone().unwrap_or_else(Lockfile::new);
        let min = (args.min_margin * TGAS).round() as u64;
        let margin = Margin { percent: args.margin, min };
        if tests_ok {
            // Only bounds measured again hold for the installed tools.
            tools.stamp(&mut lock);
            lock.apply(&observations, margin);
        } else {
            lock.raise(&observations, margin);
        }
        if existing.as_ref() == Some(&lock) {
            continue;
        }
        changed = true;
        reshaped |= lock.reshapes(existing.as_ref());
        std::fs::write(&path, lock.render()).map_err(|e| format!("{}: {e}", path.display()))?;
        eprintln!("wrote {}", path.display());
        if created {
            created_any.push(package.to_owned());
        }
    }

    // near-flow's own defaults are wrong, whatever the contract does.
    if !defaults_exceeded.is_empty() {
        return Err(format!(
            "near-flow's defaults are too low; please report this at \
             https://github.com/encody/near-flow/issues:\n  {}",
            defaults_exceeded.join("\n  ")
        ));
    }
    if !violations.is_empty() {
        return Err(format!(
            "{} problem(s): rerun without `--check` to update {FILE_NAME}, and raise `reserve_gas` settings \
             below their measured usage:\n  {}",
            violations.len(),
            violations.join("\n  ")
        ));
    }
    Ok(Pass { tests_ok, changed, created: created_any, reshaped })
}

/// Release Wasm files larger than their crate's profiled one.
fn wasm_violations(meta: &Metadata, wasm: &[PathBuf]) -> Result<Vec<String>, String> {
    let mut violations = Vec::new();
    for wasm in wasm {
        let stem = wasm.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        // Named after the crate's cdylib target (`[lib] name`, else the package's).
        let builds = |p: &&Package| {
            p.targets.iter().any(|t| t.kind.iter().any(|k| k == "cdylib") && t.name.replace('-', "_") == stem)
        };
        let Some(package) = meta.packages.iter().find(builds) else {
            return Err(format!("{}: no workspace member's cdylib is named after it", wasm.display()));
        };
        let path = package.manifest_path.parent().expect("manifest has a directory").join(FILE_NAME);
        let code = std::fs::read(wasm).map_err(|e| format!("{}: {e}", wasm.display()))?;
        let bytes = code.len() as u64;
        let lock = Lockfile::load(&path, false)?.lockfile().unwrap_or_else(Lockfile::new);
        let found = [lock.code_violation(bytes), lock.compiler_violation(&code)];
        if found.iter().all(Option::is_none) {
            let profiled = lock.code_size.expect("a lockfile with no size is a violation");
            println!("{}: {bytes} bytes, within the {profiled} bytes profiled", wasm.display());
        }
        violations.extend(found.into_iter().flatten().map(|v| format!("{}: {v}", package.name)));
    }
    Ok(violations)
}

fn check_wasm(wasm: &[PathBuf]) -> Result<(), String> {
    let violations = wasm_violations(&metadata()?, wasm)?;
    if violations.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} problem(s): profile the build you deploy:\n  {}",
        violations.len(),
        violations.join("\n  ")
    ))
}

/// A file for the tests to write to, `<target>/<dir>/<stem>-<pid>.jsonl`,
/// without what an earlier run wrote. The process id keeps runs that share a
/// target dir from reading each other's lines.
fn fresh_out(meta: &Metadata, dir: &str, stem: &str) -> Result<RunFile, String> {
    let dir = meta.target_directory.join(dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let out = dir.join(format!("{stem}-{}.jsonl", std::process::id()));
    match std::fs::remove_file(&out) {
        Ok(()) => Ok(RunFile(out)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(RunFile(out)),
        Err(e) => Err(format!("{}: {e}", out.display())),
    }
}

/// One run's file, removed when the run is done with it, so that runs don't
/// leave one file each behind in the target dir.
struct RunFile(PathBuf);

impl Drop for RunFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The largest budget of a flow's runs.
fn largest(runs: &[near_flow_gas::budget::Budget]) -> &near_flow_gas::budget::Budget {
    runs.iter().max_by_key(|b| b.total).expect("a flow ran")
}

/// `cargo near-flow budget`.
fn budget(args: BudgetArgs) -> Result<(), String> {
    use near_flow_gas::budget::{tgas_thousandths, Budget, OUT_ENV};
    let file = fresh_out(&metadata()?, "near-flow-budget", "budgets")?;
    let out = &file.0;
    let mut test = cargo();
    test.arg("test");
    if let Some(package) = &args.package {
        test.args(["--package", package]);
    }
    // The report goes to stdout; the tests' output to stderr.
    let status = test
        .args(&args.test_args)
        .env(OUT_ENV, out)
        .stdout(std::io::stderr())
        .status()
        .map_err(|e| format!("running `cargo test`: {e}"))?;
    let tests_failed = !status.success();
    let failed = "`cargo test` failed; the budgets shown are from the tests that ran";

    let recorded: Vec<Budget> =
        near_flow_profile::read_lines(out).map_err(|e| format!("{}: {e}", out.display()))?;
    // Each flow's runs.
    let mut flows: BTreeMap<(String, String), Vec<Budget>> = BTreeMap::new();
    for b in recorded {
        flows.entry((b.package.clone(), b.flow.clone())).or_default().push(b);
    }
    if flows.is_empty() {
        return Err(if tests_failed {
            failed.to_owned()
        } else {
            "no flow entry ran natively. Budgets are recorded by unit tests that start a flow, with \
             `FlowTester` or by calling its method"
                .to_owned()
        });
    }

    match &args.flow {
        Some(flow) => {
            let matching: Vec<_> = flows.iter().filter(|((_, f), _)| f == flow).collect();
            if matching.is_empty() {
                let known: Vec<String> = flows.keys().map(|(p, f)| format!("{p}: {f}")).collect();
                let mut message =
                    format!("no test ran flow `{flow}`; these did run:\n  {}", known.join("\n  "));
                if tests_failed {
                    message = format!("{failed}, and {message}");
                }
                return Err(message);
            }
            for (_, runs) in matching {
                println!("{}", largest(runs));
                if runs.len() > 1 {
                    println!("(the largest of {} runs)\n", runs.len());
                }
            }
        }
        None => {
            let width = flows.keys().map(|(_, f)| f.chars().count()).max().unwrap_or(0);
            let mut package = None;
            for ((p, f), runs) in &flows {
                if package != Some(p) {
                    println!("{p}");
                    package = Some(p);
                }
                let shown = if runs.len() == 1 {
                    "1 run".to_owned()
                } else {
                    format!("largest of {} runs", runs.len())
                };
                println!("  {f:<width$}  {:>12}  ({shown})", tgas_thousandths(largest(runs).total));
            }
            println!("\nRun `cargo near-flow budget <flow>` for what one is made of.");
        }
    }
    if tests_failed {
        return Err(failed.to_owned());
    }
    Ok(())
}

fn main() -> ExitCode {
    let result = match Cargo::parse() {
        Cargo::NearFlow(NearFlow::Profile(args)) => run(args),
        Cargo::NearFlow(NearFlow::CheckWasm { wasm }) => check_wasm(&wasm),
        Cargo::NearFlow(NearFlow::Budget(args)) => budget(args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("cargo near-flow: {message}");
            ExitCode::FAILURE
        }
    }
}
