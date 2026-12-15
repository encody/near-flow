//! Shared by the sandbox test binaries: building the contracts, accounts at
//! fixed names, and recording gas for `cargo near-flow profile`.
#![allow(dead_code)] // each test binary uses some of these

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use near_workspaces::network::Sandbox;
use near_workspaces::result::ExecutionFinalResult;
use near_workspaces::types::NearToken;
use near_workspaces::{Account, AccountId, Contract, Worker};
use serde_json::json;

/// Builds the contracts for the NEAR VM once per test binary.
///
/// The probe is built with near-flow's `trace` feature (as a testnet
/// deployment would be), in its own cargo invocation: Cargo unifies features
/// across one build, so building it together with the exchange would turn
/// tracing on for the exchange too. Under `cargo near-flow profile`, both are
/// built with near-flow's `profile` feature.
pub fn wasm(package: &str) -> Vec<u8> {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    let dir = BUILT.get_or_init(|| {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let profiling = near_flow_profile::profiling();
        let target = root.join(if profiling { "target/sandbox-wasm-profile" } else { "target/sandbox-wasm" });
        let rustflags = rustflags(&root).join("\x1f");
        let build = |packages: &[&str], features: Option<&str>| {
            let mut cmd = Command::new(env!("CARGO"));
            cmd.current_dir(&root)
                .env("CARGO_ENCODED_RUSTFLAGS", &rustflags)
                .args(["build", "--release", "--target", "wasm32-unknown-unknown"])
                .arg("--target-dir")
                .arg(&target);
            for p in packages {
                cmd.args(["-p", p]);
            }
            let mut features: Vec<&str> = features.into_iter().collect();
            if profiling {
                features.push(near_flow_profile::CONTRACT_FEATURE);
            }
            if !features.is_empty() {
                cmd.args(["--features", &features.join(",")]);
            }
            assert!(cmd.status().expect("cargo build").success(), "building {packages:?} failed");
        };
        build(
            &[
                "near-flow-example-exchange",
                "near-flow-example-fungible-token",
                "near-flow-example-mock-ft",
                "near-flow-example-mock-receiver",
                "near-flow-example-mock-signer",
                "near-flow-example-portfolio",
                "near-flow-example-swap",
            ],
            None,
        );
        build(&["near-flow-example-probe"], Some("near-flow-example-probe/trace"));
        target.join("wasm32-unknown-unknown/release")
    });
    let wasm = std::fs::read(dir.join(format!("{}.wasm", package.replace('-', "_")))).unwrap_or_else(|e| {
        panic!("no wasm for {package} ({e}): add it to the packages `wasm` builds, in tests/common/mod.rs")
    });
    near_flow_profile::record_code(package, &wasm);
    wasm
}

/// The flags the contracts are built with: `--cfg near` and MVP Wasm for
/// the NEAR VM, and stable source paths. Panic locations embed the paths of
/// dependencies and the standard library, so the Wasm's size, which
/// flow-gas.lock records, would otherwise depend on where the Cargo home and
/// the toolchain live. The standard library's source is at
/// `/rustc/<commit hash>` in the toolchain, or in the sysroot when `rust-src`
/// is installed: both end up as the former.
fn rustflags(root: &Path) -> Vec<String> {
    let bin = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let rustc = |arg: &str| {
        let out = Command::new(&bin).current_dir(root).arg(arg).output().expect("rustc");
        assert!(out.status.success(), "rustc {arg} failed");
        String::from_utf8(out.stdout).expect("rustc's output is UTF-8")
    };
    let sysroot = PathBuf::from(rustc("--print=sysroot").trim());
    let version = rustc("-vV");
    let commit = version.lines().find_map(|l| l.strip_prefix("commit-hash: ")).expect("rustc's commit hash");
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo")))
        .expect("CARGO_HOME or HOME");
    let remap = |from: &Path, to: &str| format!("--remap-path-prefix={}={to}", from.display());
    let mut flags: Vec<String> =
        ["--cfg", "near", "-C", "link-arg=-s", "-C", "target-cpu=mvp"].map(String::from).into();
    flags.push(remap(&cargo_home, "/cargo"));
    flags.push(remap(&sysroot.join("lib/rustlib/src/rust"), &format!("/rustc/{commit}")));
    flags
}

/// An account at a fixed name under the sandbox's root account. Random
/// names (`dev_deploy`) put accounts at different places in the state trie
/// on each run, which changes the gas a receipt spends reading it: fixed
/// names make profiled gas reproducible.
pub async fn account(worker: &Worker<Sandbox>, name: &str) -> anyhow::Result<Account> {
    Ok(worker
        .root_account()?
        .create_subaccount(name)
        .initial_balance(NearToken::from_near(100))
        .transact()
        .await?
        .into_result()?)
}

/// `package` deployed at a fixed name (see [`account`]).
pub async fn deploy(worker: &Worker<Sandbox>, name: &str, package: &str) -> anyhow::Result<Contract> {
    Ok(account(worker, name).await?.deploy(&wasm(package)).await?.into_result()?)
}

pub async fn record(worker: &Worker<Sandbox>, res: ExecutionFinalResult) -> ExecutionFinalResult {
    near_flow_profile::record(worker, &res).await;
    res
}

pub fn failure_text(res: &ExecutionFinalResult) -> String {
    format!("{:?}", res.failures())
}

/// The example NEP-141 token at `name`, `owner` holding all `supply`.
pub async fn example_token(
    worker: &Worker<Sandbox>,
    name: &str,
    owner: &Account,
    supply: &str,
) -> anyhow::Result<Contract> {
    let token = deploy(worker, name, "near-flow-example-fungible-token").await?;
    token
        .call("new")
        .args_json(json!({
            "owner_id": owner.id(),
            "total_supply": supply,
            "metadata": { "spec": "ft-1.0.0", "name": name, "symbol": name, "decimals": 0 },
        }))
        .transact()
        .await?
        .into_result()?;
    Ok(token)
}

/// `payer` registers `account` with `token` (NEP-145), at its minimum.
pub async fn ft_register(payer: &Account, token: &Contract, account: &AccountId) -> anyhow::Result<()> {
    let bounds: serde_json::Value = token.view("storage_balance_bounds").await?.json()?;
    let cost: u128 = bounds["min"].as_str().expect("a U128 string").parse()?;
    payer
        .call(token.id(), "storage_deposit")
        .args_json(json!({ "account_id": account }))
        .deposit(NearToken::from_yoctonear(cost))
        .transact()
        .await?
        .into_result()?;
    Ok(())
}

pub async fn ft_balance(token: &Contract, account: &AccountId) -> anyhow::Result<u128> {
    let balance: String =
        token.view("ft_balance_of").args_json(json!({ "account_id": account })).await?.json()?;
    Ok(balance.parse()?)
}
