//! The contract on a sandbox node, built with `cargo near build`. Under
//! `cargo near-flow profile`, this test is what measures `double`'s gas.

use near_kit::Gas;
use near_kit::transaction::FunctionCall;
use serde_json::json;

#[tokio::test]
async fn double_doubles_the_count() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let counter = sb.deploy("counter", "near-flow-starter").await?;
        let id = counter.account_id().clone();
        let call = |method: &str| FunctionCall::new(method).args(json!({})).gas(Gas::from_tgas(300));
        for method in ["new", "increment", "increment", "increment"] {
            counter.transaction(id.clone()).add_action(call(method)).await?.result()?;
        }
        let res = counter.transaction(id.clone()).add_action(call("double")).await?;
        assert_eq!(res.json::<Option<u64>>()?, Some(6));
        anyhow::Ok(())
    })
    .await
}
