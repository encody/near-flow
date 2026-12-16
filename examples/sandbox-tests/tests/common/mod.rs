//! Shared by the sandbox test binaries.
#![allow(dead_code)] // each test binary uses some of these

use near_flow_profile::{Build, Sandbox};
use near_workspaces::result::ExecutionFinalResult;
use near_workspaces::types::NearToken;
use near_workspaces::{Account, AccountId, Contract};
use serde_json::json;

/// The probe, built with near-flow's `trace` feature, as a testnet
/// deployment would be.
pub fn probe() -> Build {
    Build::package("near-flow-example-probe").features(["trace"])
}

pub fn failure_text(res: &ExecutionFinalResult) -> String {
    format!("{:?}", res.failures())
}

/// The example NEP-141 token at `name`, `owner` holding all `supply`.
pub async fn example_token(
    sb: &Sandbox,
    name: &str,
    owner: &Account,
    supply: &str,
) -> anyhow::Result<Contract> {
    let token = sb.deploy(name, "near-flow-example-fungible-token").await?;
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
