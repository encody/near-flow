//! A flow that awaits a call to itself (#74).

mod common;

use common::{call, deploy_new, failure_text, probe, send, succeeded};
use near_kit::rpc::FinalExecutionOutcome;
use near_kit::transaction::FunctionCall;
use near_kit::Gas;
use serde_json::json;

fn levels(res: &FinalExecutionOutcome) -> Option<u32> {
    res.json::<u32>().ok()
}

/// The prepaid gas a flow's entry says it needs at least, from its refusal.
fn needs(res: &FinalExecutionOutcome) -> Option<u64> {
    let text = failure_text(res);
    text.split("of prepaid gas (").nth(1)?.split(" gas)").next()?.parse().ok()
}

#[tokio::test]
async fn explore_flow_to_flow() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let asker = deploy_new(sb, "probe", probe()).await?;
        let other = deploy_new(sb, "other", probe()).await?;
        let user = sb.account("user").await?;
        let res = send(&user, &asker, call("ask_flow", json!({ "target": other }))).await?;
        println!("max gas: {:?}", res.json::<Option<u32>>().ok());
        if near_flow_profile::profiling() {
            return Ok(());
        }
        let ask = |gas: u64| {
            send(&user, &asker, FunctionCall::new("ask_flow").args(json!({ "target": other })).gas(Gas::from_gas(gas)))
        };
        let budget = needs(&ask(Gas::from_tgas(5).as_gas()).await?).expect("a budget");
        for extra in [0u64, 5, 10, 15, 20, 30] {
            let res = ask(budget + extra * 1_000_000_000_000).await?;
            let f = failure_text(&res);
            println!(
                "budget {:.1} Tgas + {extra} Tgas: result={:?} {}",
                budget as f64 / 1e12,
                res.json::<Option<u32>>().ok(),
                &f[..f.len().min(160)]
            );
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn explore() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let probe = deploy_new(sb, "probe", probe()).await?;
        let user = sb.account("user").await?;
        for depth in [0u32, 1, 2, 3] {
            let res = send(&user, &probe, call("descend", json!({ "depth": depth }))).await?;
            println!("max gas, depth {depth}: ok={} levels={:?}", succeeded(&res), levels(&res));
        }
        if near_flow_profile::profiling() {
            return Ok(());
        }
        for depth in [0u32, 1, 2, 3, 4, 6, 8, 12, 16] {
            for tgas in [20u64, 40, 60, 100, 150, 200, 300] {
                let c = FunctionCall::new("descend").args(json!({ "depth": depth })).gas(Gas::from_tgas(tgas));
                let res = send(&user, &probe, c).await?;
                let f = failure_text(&res);
                println!(
                    "depth {depth:2} at {tgas:3} Tgas: ok={} levels={:?} {}",
                    succeeded(&res),
                    levels(&res),
                    &f[..f.len().min(200)]
                );
            }
        }
        Ok(())
    })
    .await
}
