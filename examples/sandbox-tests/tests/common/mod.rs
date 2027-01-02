//! Shared by the sandbox test binaries.
#![allow(dead_code)] // each test binary uses some of these

use near_flow_profile::{Build, Sandbox};
use near_kit::rpc::FinalExecutionOutcome;
use near_kit::transaction::FunctionCall;
use near_kit::{AccountId, Gas, NearToken, SigningNear};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

/// The most gas a transaction can attach.
pub const MAX_GAS: Gas = Gas::from_tgas(300);

/// The probe, built with near-flow's `trace` feature, as a testnet
/// deployment would be.
pub fn probe() -> Build {
    Build::package("near-flow-example-probe").features(["trace"])
}

/// A call of `method` with JSON `args` and all the gas a transaction can
/// attach.
pub fn call(method: &str, args: Value) -> FunctionCall {
    FunctionCall::new(method).args(args).gas(MAX_GAS)
}

/// `who` sends `call` to `contract`. A failed receipt is in the outcome.
pub async fn send(
    who: &SigningNear,
    contract: &AccountId,
    call: FunctionCall,
) -> anyhow::Result<FinalExecutionOutcome> {
    Ok(who.transaction(contract.clone()).add_action(call).await?)
}

/// `contract`'s view `method`, with JSON `args`.
pub async fn view<T: DeserializeOwned + Send + 'static>(
    sb: &Sandbox,
    contract: &AccountId,
    method: &str,
    args: Value,
) -> anyhow::Result<T> {
    Ok(sb.near().view(contract.clone(), method).args(args).await?)
}

/// `contract` deployed at `name` and initialized with `new()`.
pub async fn deploy_new(sb: &Sandbox, name: &str, contract: impl Into<Build>) -> anyhow::Result<AccountId> {
    let account = sb.deploy(name, contract).await?;
    let id = account.account_id().clone();
    send(&account, &id, call("new", json!({}))).await?.result()?;
    Ok(id)
}

pub fn failure_text(res: &FinalExecutionOutcome) -> String {
    format!("{:?}", res.receipt_failures().collect::<Vec<_>>())
}

/// Whether the transaction and every receipt succeeded.
pub fn succeeded(res: &FinalExecutionOutcome) -> bool {
    res.is_success() && res.receipt_failures().next().is_none()
}

/// The example NEP-141 token at `name`, `owner` holding all `supply`.
pub async fn example_token(
    sb: &Sandbox,
    name: &str,
    owner: &SigningNear,
    supply: &str,
) -> anyhow::Result<AccountId> {
    let token = sb.deploy(name, "near-flow-example-fungible-token").await?;
    let args = json!({
        "owner_id": owner.account_id(),
        "total_supply": supply,
        "metadata": { "spec": "ft-1.0.0", "name": name, "symbol": name, "decimals": 0 },
    });
    send(&token, token.account_id(), call("new", args)).await?.result()?;
    Ok(token.account_id().clone())
}

/// `payer` registers `account` with `token` (NEP-145), at its minimum.
pub async fn ft_register(payer: &SigningNear, token: &AccountId, account: &AccountId) -> anyhow::Result<()> {
    let bounds: Value = payer.near().view(token.clone(), "storage_balance_bounds").await?;
    let cost: u128 = bounds["min"].as_str().expect("a U128 string").parse()?;
    let register = call("storage_deposit", json!({ "account_id": account }));
    send(payer, token, register.deposit(NearToken::from_yoctonear(cost))).await?.result()?;
    Ok(())
}

pub async fn ft_balance(sb: &Sandbox, token: &AccountId, account: &AccountId) -> anyhow::Result<u128> {
    let balance: String = view(sb, token, "ft_balance_of", json!({ "account_id": account })).await?;
    Ok(balance.parse()?)
}
