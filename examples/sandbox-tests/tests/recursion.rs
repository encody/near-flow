//! Calls that come back (ADR 0010): a flow that awaits itself with a
//! reserved depth, and a flow that awaits another flow.

mod common;

use common::{call, deploy_new, failure_text, probe, send, succeeded};
use near_flow_profile::Sandbox;
use near_kit::rpc::FinalExecutionOutcome;
use near_kit::transaction::FunctionCall;
use near_kit::{AccountId, Gas, SigningNear};
use serde_json::json;

/// A flow's two figures from its entry's refusal: the minimum it demands
/// with its calls' arguments, and the budget that guarantees its calls'
/// reserved depths (the minimum when there are none).
fn figures(res: &FinalExecutionOutcome) -> (u64, u64) {
    let text = failure_text(res);
    // The gas in the parentheses after `marker`.
    let gas_after = |marker: &str| -> Option<u64> {
        text.split(marker).nth(1)?.split('(').nth(1)?.split(" gas)").next()?.parse().ok()
    };
    let minimum = gas_after("up to ")
        .or_else(|| gas_after("needs at least "))
        .unwrap_or_else(|| panic!("no minimum in {text:?}"));
    let budget = text.contains("for the depths its calls reserve").then(|| {
        let before = text.split(" gas) for the depths").next().unwrap();
        before.rsplit('(').next().unwrap().parse().unwrap()
    });
    (minimum, budget.unwrap_or(minimum))
}

async fn descend(
    user: &SigningNear,
    probe: &AccountId,
    depth: u32,
    gas: Gas,
) -> anyhow::Result<FinalExecutionOutcome> {
    send(user, probe, FunctionCall::new("descend").args(json!({ "depth": depth })).gas(gas)).await
}

/// Calls `method` with too little gas to read its figures.
async fn figures_of(sb: &Sandbox, probe: &AccountId, method: &str, args: serde_json::Value) -> (u64, u64) {
    let user = sb.account("asker").await.unwrap();
    let res = send(&user, probe, FunctionCall::new(method).args(args).gas(Gas::from_tgas(5))).await.unwrap();
    assert!(!succeeded(&res), "5 Tgas was enough for `{method}`");
    figures(&res)
}

/// Attaching its budget, `descend` goes as deep as its call reserves, 3
/// times back to itself: 4 levels below the first. Its minimum starts it,
/// but guarantees no level.
#[tokio::test]
async fn a_reserved_depth_is_guaranteed_by_the_budget() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let probe = deploy_new(sb, "probe", probe()).await?;
        let user = sb.account("user").await?;
        // At the deepest reserved, so profiling sees the call come back.
        let res = send(&user, &probe, call("descend", json!({ "depth": 4 }))).await?;
        assert_eq!(res.json::<u32>()?, 4, "{}", failure_text(&res));
        if near_flow_profile::profiling() {
            return Ok(());
        }
        let (minimum, budget) = figures_of(sb, &probe, "descend", json!({ "depth": 4 })).await;
        assert!(budget > minimum, "the budget {budget} should be above the minimum {minimum}");
        let res = descend(&user, &probe, 4, Gas::from_gas(budget)).await?;
        assert_eq!(res.json::<u32>()?, 4, "{}", failure_text(&res));
        // Its minimum runs the flow, and the call fails cleanly.
        let res = descend(&user, &probe, 4, Gas::from_gas(minimum)).await?;
        assert!(res.json::<u32>()? < 4, "{}", failure_text(&res));
        Ok(())
    })
    .await
}

/// Deeper than reserved, a level runs on the gas that reaches it, and the
/// one it can't start is refused: the flow above handles the failed call.
/// Not while profiling, which fails on a call that comes back deeper than
/// it reserves.
#[tokio::test]
async fn deeper_than_reserved_is_refused_where_gas_runs_out() -> anyhow::Result<()> {
    if near_flow_profile::profiling() {
        return Ok(());
    }
    near_flow_profile::sandbox(async |sb| {
        let probe = deploy_new(sb, "probe", probe()).await?;
        let user = sb.account("user").await?;
        let (_, budget) = figures_of(sb, &probe, "descend", json!({ "depth": 4 })).await;
        let res = descend(&user, &probe, 10, Gas::from_gas(budget)).await?;
        let levels = res.json::<u32>()?;
        assert!((4..10).contains(&levels), "{levels} levels");
        // The flow succeeded; a nested level was refused for its gas.
        assert!(failure_text(&res).contains("needs at least"), "{}", failure_text(&res));
        Ok(())
    })
    .await
}

/// A flow awaiting another flow, whose entry demands more than it burns:
/// the interface states the callee's minimum, so the caller's budget holds
/// it.
#[tokio::test]
async fn a_flow_awaits_a_flow_within_its_budget() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let asker = deploy_new(sb, "probe", probe()).await?;
        let other = deploy_new(sb, "other", probe()).await?;
        let user = sb.account("user").await?;
        let ask = |gas: Gas| {
            send(&user, &asker, FunctionCall::new("ask_flow").args(json!({ "target": other })).gas(gas))
        };
        let res = ask(Gas::from_tgas(300)).await?;
        assert_eq!(res.json::<Option<u32>>()?, Some(0), "{}", failure_text(&res));
        if near_flow_profile::profiling() {
            return Ok(());
        }
        let (minimum, budget) = figures_of(sb, &asker, "ask_flow", json!({ "target": other })).await;
        assert_eq!(minimum, budget, "`ask_flow` reserves no depth");
        let res = ask(Gas::from_gas(minimum)).await?;
        assert_eq!(res.json::<Option<u32>>()?, Some(0), "{}", failure_text(&res));
        Ok(())
    })
    .await
}
