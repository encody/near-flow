//! End-to-end: the example exchange and a mock token on a NEAR sandbox node.
//!
//! These run real receipts: entry → call → `__flow_*_resume` →
//! `__flow_*_finalize` → (next step | value | `__flow_reject`).

use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

use near_workspaces::network::Sandbox;
use near_workspaces::operations::Function;
use near_workspaces::result::ExecutionFinalResult;
use near_workspaces::types::{Gas, NearToken};
use near_workspaces::{Account, Contract, Worker};
use serde_json::{json, Value};

/// Builds the contracts for the NEAR VM once per test binary.
///
/// The probe is built with near-flow's `trace` feature (as a testnet
/// deployment would be), in its own cargo invocation: Cargo unifies features
/// across one build, so building it together with the exchange would turn
/// tracing on for the exchange too. Under `cargo near-flow profile`, both are
/// built with near-flow's `profile` feature.
fn wasm(package: &str) -> Vec<u8> {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    let dir = BUILT.get_or_init(|| {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let profiling = near_flow_profile::profiling();
        let target = root.join(if profiling { "target/sandbox-wasm-profile" } else { "target/sandbox-wasm" });
        let build = |packages: &[&str], features: Option<&str>| {
            let mut cmd = Command::new(env!("CARGO"));
            cmd.current_dir(&root)
                .env("RUSTFLAGS", "--cfg near -C link-arg=-s -C target-cpu=mvp")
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
            &["near-flow-example-exchange", "near-flow-example-mock-ft", "near-flow-example-mock-signer"],
            None,
        );
        build(&["near-flow-example-probe"], Some("near-flow-example-probe/trace"));
        target.join("wasm32-unknown-unknown/release")
    });
    let wasm = std::fs::read(dir.join(format!("{}.wasm", package.replace('-', "_")))).expect("wasm");
    near_flow_profile::record_code(package, &wasm);
    wasm
}

/// An account at a fixed name under the sandbox's root account. Random
/// names (`dev_deploy`) put accounts at different places in the state trie
/// on each run, which changes the gas a receipt spends reading it: fixed
/// names make profiled gas reproducible.
async fn account(worker: &Worker<Sandbox>, name: &str) -> anyhow::Result<Account> {
    Ok(worker
        .root_account()?
        .create_subaccount(name)
        .initial_balance(NearToken::from_near(100))
        .transact()
        .await?
        .into_result()?)
}

/// `package` deployed at a fixed name (see [`account`]).
async fn deploy(worker: &Worker<Sandbox>, name: &str, package: &str) -> anyhow::Result<Contract> {
    Ok(account(worker, name).await?.deploy(&wasm(package)).await?.into_result()?)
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
    let exchange = deploy(&worker, "exchange", "near-flow-example-exchange").await?;
    let ft = deploy(&worker, "ft", "near-flow-example-mock-ft").await?;
    let ft2 = deploy(&worker, "ft2", "near-flow-example-mock-ft").await?;
    for c in [&exchange, &ft, &ft2] {
        c.call("new").transact().await?.into_result()?;
    }
    let user = account(&worker, "user").await?;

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
        Ok(record(
            &self.worker,
            self.user.call(self.exchange.id(), method).args_json(args).max_gas().transact().await?,
        )
        .await)
    }
}

/// Records the transaction's gas under `cargo near-flow profile`.
async fn record(worker: &Worker<Sandbox>, res: ExecutionFinalResult) -> ExecutionFinalResult {
    near_flow_profile::record(worker, &res).await;
    res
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

    // near-sdk's untyped builder, made awaitable with `.returns::<U128>()`.
    let res = env.call("holdings_untyped", json!({ "token": env.ft.id() })).await?;
    assert!(res.is_success(), "{res:#?}");
    assert_eq!(res.json::<String>()?, "20");

    // Generated callbacks are private.
    let res = env.call("__flow_withdraw_finalize", json!({})).await?;
    assert!(res.is_failure());
    let res = env.call("__flow_reject", json!({})).await?;
    assert!(failure_text(&res).contains("private"), "{}", failure_text(&res));
    let res = env.call("__flow_wrap", json!({})).await?;
    assert!(failure_text(&res).contains("private"), "{}", failure_text(&res));

    let _ = NearToken::from_yoctonear(0);
    Ok(())
}

#[tokio::test]
async fn failure_semantics_on_chain() -> anyhow::Result<()> {
    let worker = near_workspaces::sandbox().await?;
    let probe = deploy(&worker, "probe", "near-flow-example-probe").await?;
    let ft = deploy(&worker, "ft", "near-flow-example-mock-ft").await?;
    probe.call("new").transact().await?.into_result()?;
    ft.call("new").transact().await?.into_result()?;
    ft.call("mint")
        .args_json(json!({ "account_id": probe.id(), "amount": "42" }))
        .transact()
        .await?
        .into_result()?;
    let user = account(&worker, "user").await?;

    let state = || async {
        let s: (String, String, u64) = probe.view("state").await?.json()?;
        let locked: bool = probe.view("is_locked").args_json(json!({ "token": ft.id() })).await?.json()?;
        anyhow::Ok((s, locked))
    };
    let run = |token: &near_workspaces::AccountId, amount: &'static str, end: &'static str| {
        user.call(probe.id(), "reserve_and_check")
            .args_json(json!({ "token": token, "amount": amount, "end": end }))
            .max_gas()
            .transact()
    };

    // A panic in the step after a successful call: that step's write
    // reverts, step 0's reservation stands (no compensation runs), the
    // finalizer releases the lock and the flow fails.
    let res = record(&worker, run(ft.id(), "5", "panic").await?).await;
    assert!(res.is_failure(), "{res:#?}");
    let text = failure_text(&res);
    assert!(text.contains("step 1 panicked"), "{text}");
    assert_eq!(state().await?, (("5".into(), "0".into(), 0), false));

    // `Err` in a later step: the step commits, the lock is released, then the
    // caller sees a failure.
    let res = record(&worker, run(ft.id(), "3", "err").await?).await;
    assert!(res.is_failure(), "{res:#?}");
    assert!(failure_text(&res).contains("asked to fail"), "{}", failure_text(&res));
    assert_eq!(state().await?, (("8".into(), "0".into(), 1), false));

    // The call reverts (the probe account itself is not a token): the
    // `else` branch undoes the reservation and that undo commits.
    let res = record(&worker, run(probe.id(), "4", "ok").await?).await;
    assert!(res.is_failure(), "{res:#?}");
    assert!(failure_text(&res).contains("balance read reverted"), "{}", failure_text(&res));
    assert_eq!(state().await?, (("8".into(), "4".into(), 1), false));

    // `Ok`: committed, and the lock is released.
    let res = record(&worker, run(ft.id(), "7", "ok").await?).await;
    assert!(res.is_success(), "{res:#?}");
    assert_eq!(res.json::<String>()?, "42");
    assert_eq!(state().await?, (("15".into(), "4".into(), 2), false));
    Ok(())
}

#[tokio::test]
async fn nested_finalizers_and_forward_on_chain() -> anyhow::Result<()> {
    let worker = near_workspaces::sandbox().await?;
    let probe = deploy(&worker, "probe", "near-flow-example-probe").await?;
    let ft = deploy(&worker, "ft", "near-flow-example-mock-ft").await?;
    probe.call("new").transact().await?.into_result()?;
    ft.call("new").transact().await?.into_result()?;
    ft.call("mint")
        .args_json(json!({ "account_id": probe.id(), "amount": "42" }))
        .transact()
        .await?
        .into_result()?;
    let user = account(&worker, "user").await?;

    // Depth 3: the value comes back through three nested finalizers.
    let res = record(
        &worker,
        user.call(probe.id(), "three_reads")
            .args_json(json!({ "token": ft.id() }))
            .max_gas()
            .transact()
            .await?,
    )
    .await;
    assert!(res.is_success(), "{res:#?}");
    assert_eq!(res.json::<String>()?, "126");

    // `.forward()` after an `.await`: `__flow_wrap`, then the outermost
    // finalizer returns the callee's bytes.
    let res = record(
        &worker,
        user.call(probe.id(), "read_then_forward")
            .args_json(json!({ "token": ft.id(), "forward_to": ft.id() }))
            .max_gas()
            .transact()
            .await?,
    )
    .await;
    assert!(res.is_success(), "{res:#?}");
    assert_eq!(res.json::<String>()?, "42");

    // A forwarded call that reverts: the caller sees a failure, and the
    // step's own write committed.
    let res = record(
        &worker,
        user.call(probe.id(), "read_then_forward")
            .args_json(json!({ "token": ft.id(), "forward_to": probe.id() }))
            .max_gas()
            .transact()
            .await?,
    )
    .await;
    assert!(res.is_failure(), "{res:#?}");
    assert!(failure_text(&res).contains("forwarded call reverted"), "{}", failure_text(&res));
    let s: (String, String, u64) = probe.view("state").await?.json()?;
    assert_eq!(s.2, 2);
    Ok(())
}

/// A flow awaits the MPC signer's `sign`, which answers through
/// yield/resume: the request waits in the signer until the network (here,
/// the test) responds, and the flow resumes with the signature.
#[tokio::test]
async fn a_flow_awaits_a_yielded_signature() -> anyhow::Result<()> {
    let worker = near_workspaces::sandbox().await?;
    let probe = deploy(&worker, "probe", "near-flow-example-probe").await?;
    let signer = deploy(&worker, "signer", "near-flow-example-mock-signer").await?;
    probe.call("new").transact().await?.into_result()?;
    signer.call("new").transact().await?.into_result()?;
    let user = account(&worker, "user").await?;
    let sign = || {
        user.call(probe.id(), "sign_hash")
            .args_json(json!({ "signer": signer.id(), "hash": vec![7u8; 32] }))
            .max_gas()
            .transact_async()
    };
    // Waits until the signer holds a request.
    let requested = || async {
        for _ in 0..50 {
            if signer.view("pending").await?.json::<u32>()? > 0 {
                return anyhow::Ok(());
            }
            worker.fast_forward(1).await?;
        }
        anyhow::bail!("the signer never got the request")
    };

    let pending = sign().await?;
    requested().await?;
    let scalar = "ee".repeat(32);
    let signature = json!({
        "scheme": "Secp256k1",
        "big_r": { "affine_point": format!("02{}", "ab".repeat(32)) },
        "s": { "scalar": scalar },
        "recovery_id": 0,
    });
    signer.call("respond").args_json(json!({ "signature": signature })).transact().await?.into_result()?;
    let res = record(&worker, pending.await?).await;
    assert!(res.is_success(), "{res:#?}");
    assert_eq!(res.json::<String>()?, scalar);
    let s: (String, String, u64) = probe.view("state").await?.json()?;
    assert_eq!(s.2, 1, "the step after the signature committed");

    // No answer: the request times out (after 200 blocks), `sign` fails,
    // and so does the flow.
    let pending = sign().await?;
    requested().await?;
    worker.fast_forward(250).await?;
    let res = record(&worker, pending.await?).await;
    assert!(res.is_failure(), "{res:#?}");
    assert!(failure_text(&res).contains("not signed"), "{}", failure_text(&res));
    Ok(())
}

#[tokio::test]
async fn receipts_near_their_reservation_are_reported() -> anyhow::Result<()> {
    let worker = near_workspaces::sandbox().await?;
    let probe = deploy(&worker, "probe", "near-flow-example-probe").await?;
    let ft = deploy(&worker, "ft", "near-flow-example-mock-ft").await?;
    probe.call("new").transact().await?.into_result()?;
    ft.call("new").transact().await?.into_result()?;
    let run =
        |method: &'static str| probe.call(method).args_json(json!({ "token": ft.id() })).max_gas().transact();
    let res = record(&worker, run("reported_reads").await?).await;
    assert!(res.is_success() && res.receipt_failures().is_empty(), "{res:#?}");
    let lines = logs(&res);
    // A resume step's report starts its line's text or follows another note
    // in it (after `, ` with tracing, `; ` without); a finalizer's says so.
    let reported = |lines: &[String], what: &str| {
        let at = [": ", ", ", "; "].map(|sep| format!("{sep}{what} used"));
        lines
            .iter()
            .any(|l| at.iter().any(|a| l.contains(a.as_str())) && l.contains("reserved for its own code"))
    };
    for what in ["step 1", "step 2", "finalizer of step 1", "finalizer of step 2"] {
        assert!(reported(&lines, what), "{what}: {lines:#?}");
    }
    let id = lines[0].split(' ').nth(2).unwrap().trim_end_matches(':');
    let prefix = format!("near-flow: reported_reads {id}: ");
    assert!(
        lines.iter().all(|l| l.starts_with(&prefix)),
        "every line has the flow's prefix, {prefix:?}: {lines:#?}"
    );

    // A flow that fails, and one that forwards, in the step after its read.
    for method in ["reported_failure", "reported_forward"] {
        let lines = logs(&record(&worker, run(method).await?).await);
        assert!(reported(&lines, "step 1"), "{method}: {lines:#?}");
    }
    Ok(())
}

/// At the default threshold, a flow within its reservation reports nothing.
#[tokio::test]
async fn nothing_is_reported_within_the_default_threshold() -> anyhow::Result<()> {
    let worker = near_workspaces::sandbox().await?;
    let probe = deploy(&worker, "probe", "near-flow-example-probe").await?;
    let ft = deploy(&worker, "ft", "near-flow-example-mock-ft").await?;
    probe.call("new").transact().await?.into_result()?;
    ft.call("new").transact().await?.into_result()?;
    let res = record(
        &worker,
        probe.call("three_reads").args_json(json!({ "token": ft.id() })).max_gas().transact().await?,
    )
    .await;
    assert!(res.is_success(), "{res:#?}");
    let lines = logs(&res);
    assert!(!lines.iter().any(|l| l.contains("reserved for its own code")), "{lines:#?}");
    Ok(())
}

/// near-flow prices sizes at the costliest shapes per byte it measures, plus
/// a margin for other builds (`near_flow_profile::costs::prices`, which
/// near-flow embeds). Each must stay at or above what these shapes measure on
/// the probe.
#[tokio::test]
async fn decoding_ceilings_cover_costly_shapes() -> anyhow::Result<()> {
    use near_flow_profile::costs::prices::{
        BORSH_DECODE_BYTE as BORSH_DECODE, BORSH_ENCODE_BYTE as BORSH_ENCODE,
        JSON_DECODE_BYTE as JSON_DECODE, JSON_ENCODE_BYTE as JSON_ENCODE,
    };
    let worker = near_workspaces::sandbox().await?;
    let probe = deploy(&worker, "probe", "near-flow-example-probe").await?;
    probe.call("new").transact().await?.into_result()?;
    let gas = |res: &ExecutionFinalResult| res.receipt_outcomes()[0].gas_burnt.as_gas();
    let json = |v: Value| serde_json::to_vec(&json!({ "v": v })).unwrap();
    let mut over = Vec::new();
    let shapes = |n: usize| -> Vec<(&str, u64, Vec<u8>)> {
        let map: serde_json::Map<String, Value> = (0..n / 8).map(|i| (i.to_string(), json!(1))).collect();
        vec![
            ("decode_json_digits", JSON_DECODE, json(json!(vec![1u8; n / 2]))),
            ("decode_json_strings", JSON_DECODE, json(json!(vec![""; n / 3]))),
            ("decode_json_escapes", JSON_DECODE, json(json!("\u{1}".repeat(n / 6)))),
            ("decode_json_map", JSON_DECODE, json(Value::Object(map))),
            ("decode_json_arrays", JSON_DECODE, json(json!(vec![Vec::<u8>::new(); n / 3]))),
            ("decode_json_units", JSON_DECODE, json(json!(vec!["A"; n / 4]))),
            ("decode_json_u128s", JSON_DECODE, json(json!(vec![u128::MAX.to_string(); n / 42]))),
            ("decode_borsh_bytes", BORSH_DECODE, borsh::to_vec(&vec![1u8; n]).unwrap()),
            ("decode_borsh_options", BORSH_DECODE, borsh::to_vec(&vec![Some(1u8); n / 2]).unwrap()),
            ("decode_borsh_strings", BORSH_DECODE, borsh::to_vec(&vec![String::new(); n / 4]).unwrap()),
            ("decode_borsh_bools", BORSH_DECODE, borsh::to_vec(&vec![true; n]).unwrap()),
            ("decode_borsh_units", BORSH_DECODE, borsh::to_vec(&vec![0u8; n]).unwrap()),
            ("decode_borsh_blobs", BORSH_DECODE, borsh::to_vec(&vec![Vec::<u8>::new(); n / 4]).unwrap()),
            (
                "decode_borsh_set",
                BORSH_DECODE,
                borsh::to_vec(&(0..n as u16 / 2).collect::<std::collections::BTreeSet<u16>>()).unwrap(),
            ),
        ]
    };
    for ((method, ceiling, a), (_, _, b)) in shapes(1000).into_iter().zip(shapes(16_000)) {
        let ra = probe.call(method).args(a.clone()).max_gas().transact().await?;
        let rb = probe.call(method).args(b.clone()).max_gas().transact().await?;
        assert!(ra.is_success() && rb.is_success(), "{method}: {ra:#?}");
        let per_byte = (gas(&rb) - gas(&ra)).div_ceil((b.len() - a.len()) as u64);
        if per_byte > ceiling {
            over.push(format!("{method}: {per_byte} gas a byte, over the {ceiling} near-flow charges"));
        }
    }
    for shape in ["digits", "strings", "options", "arrays", "units", "bools", "set", "u128s"] {
        let encode = |n: u32| {
            let probe = probe.clone();
            async move {
                let res = probe
                    .call("encode")
                    .args_json(json!({ "shape": shape, "n": n }))
                    .max_gas()
                    .transact()
                    .await?;
                anyhow::Ok(res.json::<[u64; 4]>()?)
            }
        };
        let (a, b) = (encode(100).await?, encode(2000).await?);
        let borsh = (b[1] - a[1]).div_ceil(b[0] - a[0]);
        let json = (b[3] - a[3]).div_ceil(b[2] - a[2]);
        if borsh > BORSH_ENCODE {
            over.push(format!(
                "encoding {shape} in Borsh: {borsh} gas a byte, over the {BORSH_ENCODE} near-flow charges"
            ));
        }
        if json > JSON_ENCODE {
            over.push(format!(
                "encoding {shape} in JSON: {json} gas a byte, over the {JSON_ENCODE} near-flow charges"
            ));
        }
    }
    assert!(over.is_empty(), "{over:#?}");
    Ok(())
}

fn logs(res: &ExecutionFinalResult) -> Vec<String> {
    res.logs().into_iter().map(str::to_owned).filter(|l| l.starts_with("near-flow: ")).collect()
}

#[tokio::test]
async fn debug_tracing_on_chain() -> anyhow::Result<()> {
    let worker = near_workspaces::sandbox().await?;
    let probe = deploy(&worker, "probe", "near-flow-example-probe").await?;
    let ft = deploy(&worker, "ft", "near-flow-example-mock-ft").await?;
    probe.call("new").transact().await?.into_result()?;
    ft.call("new").transact().await?.into_result()?;
    ft.call("mint")
        .args_json(json!({ "account_id": probe.id(), "amount": "42" }))
        .transact()
        .await?
        .into_result()?;
    let user = account(&worker, "user").await?;
    let run = |end: &'static str| {
        user.call(probe.id(), "reserve_and_check")
            .args_json(json!({ "token": ft.id(), "amount": "1", "end": end }))
            .max_gas()
            .transact()
    };

    // `Ok`: entry, resume, outermost finalizer, each with a source location.
    let res = record(&worker, run("ok").await?).await;
    assert!(res.is_success(), "{res:#?}");
    let lines = logs(&res);
    assert_eq!(lines.len(), 3, "{lines:#?}");
    let id = lines[0].split(' ').nth(2).unwrap().trim_end_matches(':').to_owned();
    assert!(lines.iter().all(|l| l.contains(&id)), "every line carries the flow id: {lines:#?}");
    assert!(
        lines[0].contains("reserve_and_check") && lines[0].contains("started at examples/probe/src/lib.rs:"),
        "{}",
        lines[0]
    );
    assert!(lines[0].ends_with("Tgas"), "{}", lines[0]);
    assert!(lines[1].contains("step 1 at examples/probe/src/lib.rs:"), "{}", lines[1]);
    assert!(lines[1].contains(&format!("{} ft_balance_of committed", ft.id())), "{}", lines[1]);
    assert!(lines[2].contains("ok: tail at examples/probe/src/lib.rs:"), "{}", lines[2]);

    // `Err` in a later step: the outermost finalizer names the exit, then
    // `__flow_reject` logs the failure.
    let lines = logs(&record(&worker, run("err").await?).await);
    assert!(lines.iter().any(|l| l.contains("failed: tail at examples/probe/src/lib.rs:")), "{lines:#?}");
    assert!(lines.iter().any(|l| l.contains("rejecting: probe: asked to fail")), "{lines:#?}");

    // A panic: the outermost finalizer reports it.
    let lines = logs(&record(&worker, run("panic").await?).await);
    assert!(
        lines
            .iter()
            .any(|l| l.contains("failed: flow `reserve_and_check` failed: step 1 panicked, locks released")),
        "{lines:#?}"
    );

    // A nested finalizer that only passes the outcome up logs nothing:
    // three awaits, so entry + 3 resumes + the outermost finalizer.
    let res = record(
        &worker,
        user.call(probe.id(), "three_reads")
            .args_json(json!({ "token": ft.id() }))
            .max_gas()
            .transact()
            .await?,
    )
    .await;
    assert_eq!(logs(&res).len(), 5, "{:#?}", logs(&res));

    // `.forward()` after an `.await`: `__flow_wrap` logs the forwarded call.
    let res = record(
        &worker,
        user.call(probe.id(), "read_then_forward")
            .args_json(json!({ "token": ft.id(), "forward_to": ft.id() }))
            .max_gas()
            .transact()
            .await?,
    )
    .await;
    let lines = logs(&res);
    let id = lines[0].split(' ').nth(2).unwrap().trim_end_matches(':').to_owned();
    assert!(lines.iter().all(|l| l.contains(&id)), "every line carries the flow id: {lines:#?}");
    assert!(lines.iter().any(|l| l.ends_with("forwarded call committed")), "{lines:#?}");
    assert!(lines.iter().any(|l| l.contains("ok: forward at examples/probe/src/lib.rs:")), "{lines:#?}");
    Ok(())
}

#[tokio::test]
async fn no_tracing_without_the_feature() -> anyhow::Result<()> {
    if near_flow_profile::profiling() {
        return Ok(());
    }
    let env = setup().await?;
    let res = env.call("withdraw", json!({ "token": env.ft.id(), "amount": "1" })).await?;
    assert!(res.is_success(), "{res:#?}");
    assert!(logs(&res).is_empty(), "{:#?}", logs(&res));
    // And the strings are compiled out of the exchange's wasm.
    let exchange_wasm = wasm("near-flow-example-exchange");
    assert!(!exchange_wasm.windows(b"started at".len()).any(|w| w == b"started at"));
    assert!(wasm("near-flow-example-probe").windows(b"started at".len()).any(|w| w == b"started at"));
    Ok(())
}

/// The budget a transaction reports when it can't fund it, if it does.
fn reported(res: &ExecutionFinalResult) -> Option<u64> {
    let text = failure_text(res);
    text.split("of prepaid gas (").nth(1).and_then(|t| t.split(" gas)").next()).and_then(|g| g.parse().ok())
}

/// A flow's budget for `args`: from the first transaction too small to start
/// it (with less gas still, the receipt fails before the budget check), then,
/// funded with that, from the check of the calls its entry makes first, at
/// what they send.
async fn budget(user: &Account, contract: &Contract, method: &str, args: &Value) -> anyhow::Result<u64> {
    let call = |gas: Gas| user.call(contract.id(), method).args_json(args).gas(gas).transact();
    for tgas in 2..30 {
        let res = call(Gas::from_tgas(tgas)).await?;
        if let Some(before_step_0) = reported(&res) {
            let res = call(Gas::from_gas(before_step_0)).await?;
            return Ok(reported(&res).unwrap_or(before_step_0));
        }
        anyhow::ensure!(res.is_failure(), "{method} started with {tgas} Tgas before reporting its budget");
    }
    anyhow::bail!("{method}: no budget reported")
}

/// Funded with exactly its budget, every flow runs to the end: each receipt's
/// reservation covers its measured gas and everything it creates.
#[tokio::test]
async fn flows_complete_with_exactly_their_budget() -> anyhow::Result<()> {
    let env = setup().await?;
    let probe = deploy(&env.worker, "probe", "near-flow-example-probe").await?;
    probe.call("new").transact().await?.into_result()?;
    env.ft
        .call("mint")
        .args_json(json!({ "account_id": probe.id(), "amount": "42" }))
        .transact()
        .await?
        .into_result()?;
    let ft = env.ft.id();
    let five = vec![probe.id().clone(); 5];
    let cases: Vec<(&Contract, &str, Value)> = vec![
        (&env.exchange, "withdraw", json!({ "token": ft, "amount": "10" })),
        (&env.exchange, "withdraw_checked", json!({ "token": ft, "amount": "10", "check_liquidity": true })),
        (&env.exchange, "audit", json!({ "token_a": ft, "token_b": env.ft2.id() })),
        (&env.exchange, "holdings_untyped", json!({ "token": ft })),
        (&probe, "three_reads", json!({ "token": ft })),
        (&probe, "read_then_forward", json!({ "token": ft, "forward_to": ft })),
        // Loops and `join_at_most` are budgeted for their full bound, so use it.
        (&probe, "balances_in_turn", json!({ "token": ft, "accounts": five })),
        (&probe, "balances_at_once", json!({ "token": ft, "accounts": five })),
        // Reaches its bound in the entry receipt and ends there: `__flow_note`.
        (&probe, "balances_except", json!({ "token": ft, "accounts": five, "skip": [probe.id()] })),
    ];
    for (contract, method, args) in cases {
        let gas = budget(&env.user, contract, method, &args).await?;
        let res = record(
            &env.worker,
            env.user.call(contract.id(), method).args_json(&args).gas(Gas::from_gas(gas)).transact().await?,
        )
        .await;
        assert!(res.is_success(), "{method} with exactly {gas} gas: {res:#?}");
        assert!(res.receipt_failures().is_empty(), "{method} with exactly {gas} gas: {res:#?}");
    }
    Ok(())
}

/// The upgrade procedure: drain, then deploy in one transaction with a call
/// to `migrate`, which checks the drain and stops it.
#[tokio::test]
async fn upgrades_drain_flows_first() -> anyhow::Result<()> {
    let env = setup().await?;
    let withdraw = json!({ "token": env.ft.id(), "amount": "1" });
    let exchange_code = wasm("near-flow-example-exchange");
    let upgrade = |code: Vec<u8>| {
        let (worker, exchange) = (&env.worker, env.exchange.as_account());
        async move {
            let res = exchange
                .batch(exchange.id())
                .deploy(&code)
                .call(Function::new("migrate").args_json(json!({})).gas(Gas::from_tgas(50)))
                .transact()
                .await?;
            Ok::<_, anyhow::Error>(record(worker, res).await)
        }
    };

    // Without a drain, `migrate` refuses, and the deploy in the same
    // transaction is undone: the account still runs the exchange's code.
    let res = upgrade(wasm("near-flow-example-probe")).await?;
    assert!(failure_text(&res).contains("no drain is in progress"), "{}", failure_text(&res));
    assert!(env.exchange.view_code().await? == exchange_code, "the refused deploy was undone");

    let res = env.call("start_drain", json!({})).await?;
    assert!(failure_text(&res).contains("private"), "only the contract may drain: {}", failure_text(&res));
    env.exchange.call("start_drain").transact().await?.into_result()?;

    let res = env.call("withdraw", withdraw.clone()).await?;
    assert!(failure_text(&res).contains("the contract is draining flows"), "{}", failure_text(&res));
    assert_eq!(env.exchange_balance().await?, "100", "methods that aren't flows still work");
    assert!(env.exchange.view("drain_complete").await?.json::<bool>()?);

    // Drained: the upgrade goes through, and `migrate` let flows start again.
    let res = upgrade(exchange_code.clone()).await?;
    assert!(res.is_success(), "{res:#?}");
    let res = env.call("withdraw", withdraw).await?;
    assert!(res.is_success(), "{res:#?}");
    Ok(())
}

#[tokio::test]
async fn loops_and_join_at_most_on_chain() -> anyhow::Result<()> {
    let worker = near_workspaces::sandbox().await?;
    let probe = deploy(&worker, "probe", "near-flow-example-probe").await?;
    let ft = deploy(&worker, "ft", "near-flow-example-mock-ft").await?;
    probe.call("new").transact().await?.into_result()?;
    ft.call("new").transact().await?.into_result()?;
    ft.call("mint")
        .args_json(json!({ "account_id": probe.id(), "amount": "7" }))
        .transact()
        .await?
        .into_result()?;
    let user = account(&worker, "user").await?;
    let run = |method: &'static str, accounts: usize| {
        user.call(probe.id(), method)
            .args_json(json!({ "token": ft.id(), "accounts": vec![probe.id(); accounts] }))
            .max_gas()
            .transact()
    };

    // Past its bound, each takes the first five accounts, and the trace says
    // the bound was reached: in the next resume's first line, or in a
    // `__flow_note` receipt when the flow ends.
    for (method, what) in [("balances_in_turn", "loop at"), ("balances_at_once", "join_at_most at")] {
        for (accounts, total) in [(3, "21"), (6, "35")] {
            let res = record(&worker, run(method, accounts).await?).await;
            assert!(res.is_success(), "{method}: {res:#?}");
            let lines = logs(&res);
            let reached = lines.iter().any(|l| l.contains(what) && l.contains("reached its bound (5)"));
            assert_eq!(reached, accounts == 6, "{method} with {accounts} accounts: {lines:#?}");
            assert_eq!(res.json::<String>()?, total, "{method} with {accounts} accounts");
        }
    }

    // Every account skipped: the loop reaches its bound in the entry receipt,
    // where the flow also ends, so a `__flow_note` receipt carries the note.
    let res = record(
        &worker,
        user.call(probe.id(), "balances_except")
            .args_json(json!({ "token": ft.id(), "accounts": vec![probe.id(); 3], "skip": [probe.id()] }))
            .max_gas()
            .transact()
            .await?,
    )
    .await;
    assert!(res.is_success() && res.receipt_failures().is_empty(), "{res:#?}");
    let lines = logs(&res);
    assert!(lines.iter().any(|l| l.contains("loop at") && l.contains("reached its bound (2)")), "{lines:#?}");
    assert_eq!(res.json::<String>()?, "0");

    // Nothing skipped: two reads, and the bound is reached after the second.
    let res = record(
        &worker,
        user.call(probe.id(), "balances_except")
            .args_json(json!({ "token": ft.id(), "accounts": vec![probe.id(); 3], "skip": [] }))
            .max_gas()
            .transact()
            .await?,
    )
    .await;
    assert!(res.is_success() && res.receipt_failures().is_empty(), "{res:#?}");
    assert_eq!(res.json::<String>()?, "14");
    Ok(())
}
