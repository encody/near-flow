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
