//! `cargo near-flow profile`: runs a workspace's sandbox tests with gas
//! profiling on and writes each contract crate's `flow-gas.lock`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use near_flow_profile::{Lockfile, Observation, DEFAULT_MARGIN_PERCENT, FILE_NAME, OUT_ENV};
use serde::Deserialize;

const USAGE: &str = "\
Usage: cargo near-flow profile [--check] [--margin <percent>] [<cargo test arguments>...]

Runs `cargo test` with gas profiling on, then writes the worst gas observed for
each flow step, plus a margin (default 20%), to flow-gas.lock beside each
profiled contract crate's Cargo.toml.

  --check             Don't write: fail if any observation exceeds its locked
                      bound or has none (for CI)
  --margin <percent>  Margin added to the worst observation

Sandbox tests must build their contracts with `--features near-flow/profile`
when `near_flow_profile::profiling()` is true, and pass each transaction result
to `near_flow_profile::record`.";

struct Args {
    check: bool,
    margin: u64,
    test_args: Vec<String>,
}

/// `None` for `--help`.
fn parse_args() -> Result<Option<Args>, String> {
    let mut args = std::env::args().skip(1).peekable();
    // Invoked by cargo as `cargo-near-flow near-flow profile ..`.
    if args.peek().map(String::as_str) == Some("near-flow") {
        args.next();
    }
    match args.next().as_deref() {
        Some("profile") => {}
        Some("-h" | "--help") => return Ok(None),
        None => return Err(USAGE.to_owned()),
        Some(other) => return Err(format!("unknown command `{other}`\n\n{USAGE}")),
    }
    let mut parsed = Args { check: false, margin: DEFAULT_MARGIN_PERCENT, test_args: Vec::new() };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--check" => parsed.check = true,
            "--margin" => {
                let value = args.next().ok_or("`--margin` needs a value")?;
                parsed.margin = value.parse().map_err(|_| format!("invalid margin `{value}`"))?;
            }
            "-h" | "--help" => return Ok(None),
            _ => {
                parsed.test_args.push(arg);
                parsed.test_args.extend(args.by_ref());
            }
        }
    }
    Ok(Some(parsed))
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

fn load(path: &Path) -> Result<Option<Lockfile>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Lockfile::parse(&text).map(Some).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn run(args: Args) -> Result<(), String> {
    let meta = metadata()?;
    let dir = meta.target_directory.join("near-flow-profile");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let out = dir.join("observations.jsonl");
    match std::fs::remove_file(&out) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", out.display())),
    }

    let status = cargo()
        .arg("test")
        .args(&args.test_args)
        .env(OUT_ENV, &out)
        .status()
        .map_err(|e| format!("running `cargo test`: {e}"))?;
    if !status.success() {
        return Err(format!("`cargo test` failed; no {FILE_NAME} was changed"));
    }

    let observations = near_flow_profile::read(&out).map_err(|e| format!("{}: {e}", out.display()))?;
    if observations.is_empty() {
        return Err("no gas was recorded. Build the contracts under test with \
                    `--features near-flow/profile` when `near_flow_profile::profiling()` is true, and pass \
                    every transaction result to `near_flow_profile::record`."
            .to_owned());
    }
    let mut by_package: BTreeMap<&str, Vec<Observation>> = BTreeMap::new();
    for o in &observations {
        by_package.entry(&o.package).or_default().push(o.clone());
    }

    let mut violations = Vec::new();
    for (package, observations) in by_package {
        let Some(manifest) = meta.packages.iter().find(|p| p.name == package).map(|p| &p.manifest_path)
        else {
            eprintln!("warning: `{package}` is not a member of this workspace; skipping its observations");
            continue;
        };
        let path = manifest.parent().expect("manifest has a directory").join(FILE_NAME);
        let existing = load(&path)?;
        if args.check {
            let lock = existing.unwrap_or_else(Lockfile::new);
            violations.extend(lock.violations(&observations).into_iter().map(|v| format!("{package}: {v}")));
            continue;
        }
        let created = existing.is_none();
        let mut lock = existing.unwrap_or_else(Lockfile::new);
        lock.apply(&observations, args.margin);
        std::fs::write(&path, lock.render()).map_err(|e| format!("{}: {e}", path.display()))?;
        eprintln!("wrote {}", path.display());
        if created {
            eprintln!(
                "note: cargo doesn't yet know `{package}` depends on {FILE_NAME}; run `cargo clean -p {package}` \
                 so the next build uses it"
            );
        }
    }

    if violations.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} measurement(s) exceed {FILE_NAME}; rerun without `--check` to update it:\n  {}",
        violations.len(),
        violations.join("\n  ")
    ))
}

fn main() -> ExitCode {
    let result = parse_args().and_then(|args| match args {
        Some(args) => run(args),
        None => {
            println!("{USAGE}");
            Ok(())
        }
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("cargo near-flow: {message}");
            ExitCode::FAILURE
        }
    }
}
