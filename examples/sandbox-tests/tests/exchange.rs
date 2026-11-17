//! End-to-end: the example exchange and a mock token on a NEAR sandbox node.
//!
//! These run real receipts: entry → call → `__flow_*_resume` →
//! `__flow_*_finalize` → (next step | value | `__flow_reject`).

use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

use near_workspaces::network::Sandbox;
use near_workspaces::result::ExecutionFinalResult;
use near_workspaces::types::NearToken;
use near_workspaces::{Account, Contract, Worker};
use serde_json::{json, Value};

/// Builds the contracts for the NEAR VM once per test binary.
fn wasm(package: &str) -> Vec<u8> {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    let dir = BUILT.get_or_init(|| {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let target = root.join("target/sandbox-wasm");
        let status = Command::new(env!("CARGO"))
            .current_dir(&root)
            .env("RUSTFLAGS", "--cfg near -C link-arg=-s -C target-cpu=mvp")
            .args(["build", "--release", "--target", "wasm32-unknown-unknown"])
            .args(["-p", "near-flow-example-exchange", "-p", "near-flow-example-mock-ft"])
            .args(["-p", "near-flow-example-probe"])
            .arg("--target-dir")
            .arg(&target)
            .status()
            .expect("cargo build");
        assert!(status.success(), "building the contracts failed");
        target.join("wasm32-unknown-unknown/release")
    });
    std::fs::read(dir.join(format!("{}.wasm", package.replace('-', "_")))).expect("wasm")
}

struct Env {
    worker: Worker<Sandbox>,
    exchange: Contract,
    ft: Contract,
    ft2: Contract,
    user: Account,
}

async fn setup() -> anyhow::Result<Env> {
    let worker = near_workspaces::sandbox().await?;
    let exchange = worker.dev_deploy(&wasm("near-flow-example-exchange")).await?;
    let ft = worker.dev_deploy(&wasm("near-flow-example-mock-ft")).await?;
    let ft2 = worker.dev_deploy(&wasm("near-flow-example-mock-ft")).await?;
    for c in [&exchange, &ft, &ft2] {
        c.call("new").transact().await?.into_result()?;
    }
    let user = worker.dev_create_account().await?;

    // The user owns 100 tokens and deposits them into the exchange.
    ft.call("mint")
        .args_json(json!({ "account_id": user.id(), "amount": "100" }))
        .transact()
        .await?
        .into_result()?;
    user.call(ft.id(), "deposit")
        .args_json(json!({ "receiver_id": exchange.id(), "amount": "100" }))
        .max_gas()
        .transact()
        .await?
        .into_result()?;
    Ok(Env { worker, exchange, ft, ft2, user })
}

impl Env {
    async fn exchange_balance(&self) -> anyhow::Result<String> {
        let v: String = self
            .exchange
            .view("balance_of")
            .args_json(json!({ "account_id": self.user.id(), "token": self.ft.id() }))
            .await?
            .json()?;
        Ok(v)
    }

    async fn ft_balance(
        &self,
        ft: &Contract,
        account: &near_workspaces::AccountId,
    ) -> anyhow::Result<String> {
        Ok(ft.view("ft_balance_of").args_json(json!({ "account_id": account })).await?.json()?)
    }

    async fn call(&self, method: &str, args: Value) -> anyhow::Result<ExecutionFinalResult> {
        Ok(self.user.call(self.exchange.id(), method).args_json(args).max_gas().transact().await?)
    }
}

fn failure_text(res: &ExecutionFinalResult) -> String {
    format!("{:?}", res.failures())
}

#[tokio::test]
async fn on_chain_flows() -> anyhow::Result<()> {
    let env = setup().await?;
    let _ = &env.worker;
    assert_eq!(env.exchange_balance().await?, "100");

    // Success: one awaited call; the caller receives the flow's value.
    let res = env.call("withdraw", json!({ "token": env.ft.id(), "amount": "60" })).await?;
    assert!(res.is_success(), "{res:#?}");
    let called: Vec<String> = res.receipt_outcomes().iter().map(|o| o.executor_id.to_string()).collect();
    // entry, resume, finalize on the exchange.
    assert!(called.iter().filter(|id| *id == env.exchange.id().as_str()).count() >= 3, "{called:?}");
    assert_eq!(res.json::<String>()?, "60");
    assert_eq!(env.exchange_balance().await?, "40");
    assert_eq!(env.ft_balance(&env.ft, env.user.id()).await?, "60");

    // The token rejects the transfer: the flow refunds and then fails, so
    // the caller sees a failure but the refund is committed.
    let res = env.call("withdraw", json!({ "token": env.ft.id(), "amount": "13" })).await?;
    assert!(res.is_failure(), "{res:#?}");
    assert!(failure_text(&res).contains("TransferFailed"), "{}", failure_text(&res));
    assert_eq!(env.exchange_balance().await?, "40");
    assert_eq!(env.ft_balance(&env.ft, env.user.id()).await?, "60");

    // Failing in step 0 (before any `.await`).
    let res = env.call("withdraw", json!({ "token": env.ft.id(), "amount": "1000" })).await?;
    assert!(res.is_failure());
    assert!(failure_text(&res).contains("InsufficientBalance"), "{}", failure_text(&res));

    // An `.await` inside a branch, then a second `.await`: three receipts
    // of flow code (entry, two resumes) plus finalizers.
    let res = env
        .call("withdraw_checked", json!({ "token": env.ft.id(), "amount": "20", "check_liquidity": true }))
        .await?;
    assert!(res.is_success(), "{res:#?}");
    assert_eq!(res.json::<String>()?, "20");
    assert_eq!(env.exchange_balance().await?, "20");

    // `join!` of two calls, under a lock that is released afterwards.
    let res = env.call("audit", json!({ "token_a": env.ft.id(), "token_b": env.ft2.id() })).await?;
    assert!(res.is_success(), "{res:#?}");
    assert_eq!(res.json::<(String, String)>()?, ("20".to_owned(), "0".to_owned()));
    let res = env.call("audit", json!({ "token_a": env.ft.id(), "token_b": env.ft2.id() })).await?;
    assert!(res.is_success(), "the lock was released: {res:#?}");

    // Tail call: the caller receives the token's answer.
    let res = env.call("holdings", json!({ "token": env.ft.id() })).await?;
    assert!(res.is_success(), "{res:#?}");
    assert_eq!(res.json::<String>()?, "20");

    // Generated callbacks are private.
    let res = env.call("__flow_withdraw_finalize", json!({})).await?;
    assert!(res.is_failure());
    let res = env.call("__flow_reject", json!({})).await?;
    assert!(failure_text(&res).contains("private"), "{}", failure_text(&res));

    let _ = NearToken::from_yoctonear(0);
    Ok(())
}

#[tokio::test]
async fn guards_resolve_by_outcome_on_chain() -> anyhow::Result<()> {
    let worker = near_workspaces::sandbox().await?;
    let probe = worker.dev_deploy(&wasm("near-flow-example-probe")).await?;
    let ft = worker.dev_deploy(&wasm("near-flow-example-mock-ft")).await?;
    probe.call("new").transact().await?.into_result()?;
    ft.call("new").transact().await?.into_result()?;
    ft.call("mint")
        .args_json(json!({ "account_id": probe.id(), "amount": "42" }))
        .transact()
        .await?
        .into_result()?;
    let user = worker.dev_create_account().await?;

    let state = || async {
        let s: (String, String, u64) = probe.view("state").await?.json()?;
        let locked: bool = probe.view("is_locked").args_json(json!({ "token": ft.id() })).await?.json()?;
        anyhow::Ok((s, locked))
    };
    let run = |amount: &'static str, end: &'static str| {
        user.call(probe.id(), "reserve_and_check")
            .args_json(json!({ "token": ft.id(), "amount": amount, "end": end }))
            .max_gas()
            .transact()
    };

    // A panic in the step after the `.await`: its writes revert; the
    // finalizer compensates the carried `Reserved` guard and releases the
    // lock; then the flow fails.
    let res = run("5", "panic").await?;
    assert!(res.is_failure(), "{res:#?}");
    let text = failure_text(&res);
    assert!(text.contains("step 1 panicked"), "{text}");
    assert_eq!(state().await?, (("0".into(), "5".into(), 0), false));

    // `Err`: state commits, the guard is compensated in the same receipt,
    // then the caller sees a failure.
    let res = run("3", "err").await?;
    assert!(res.is_failure(), "{res:#?}");
    assert!(failure_text(&res).contains("asked to fail"), "{}", failure_text(&res));
    assert_eq!(state().await?, (("0".into(), "8".into(), 1), false));

    // `Ok`: the guard is kept, and the lock is still released (`ON_OK`).
    let res = run("7", "ok").await?;
    assert!(res.is_success(), "{res:#?}");
    assert_eq!(res.json::<String>()?, "42");
    assert_eq!(state().await?, (("7".into(), "8".into(), 2), false));
    Ok(())
}
