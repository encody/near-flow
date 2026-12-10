//! End-to-end: the example NEP-141 token's `ft_transfer_call` flow, with a
//! receiver that keeps, returns or reverts as its `msg` says.

mod common;

use common::{account, deploy, failure_text, record};
use near_workspaces::network::Sandbox;
use near_workspaces::result::ExecutionFinalResult;
use near_workspaces::types::NearToken;
use near_workspaces::{Account, Contract, Worker};
use serde_json::json;

struct Env {
    worker: Worker<Sandbox>,
    token: Contract,
    receiver: Contract,
    alice: Account,
}

/// Alice holds 1000; the receiver is registered.
async fn setup() -> anyhow::Result<Env> {
    let worker = near_workspaces::sandbox().await?;
    let token = deploy(&worker, "token", "near-flow-example-fungible-token").await?;
    let receiver = deploy(&worker, "receiver", "near-flow-example-mock-receiver").await?;
    let alice = account(&worker, "alice").await?;
    token
        .call("new")
        .args_json(json!({
            "owner_id": alice.id(),
            "total_supply": "1000",
            "metadata": { "spec": "ft-1.0.0", "name": "Example", "symbol": "EX", "decimals": 24 },
        }))
        .transact()
        .await?
        .into_result()?;
    let bounds: serde_json::Value = token.view("storage_balance_bounds").await?.json()?;
    let cost: u128 = bounds["min"].as_str().unwrap().parse()?;
    alice
        .call(token.id(), "storage_deposit")
        .args_json(json!({ "account_id": receiver.id() }))
        .deposit(NearToken::from_yoctonear(cost))
        .transact()
        .await?
        .into_result()?;
    Ok(Env { worker, token, receiver, alice })
}

impl Env {
    async fn transfer_call(&self, amount: &str, msg: &str) -> anyhow::Result<ExecutionFinalResult> {
        let res = self
            .alice
            .call(self.token.id(), "ft_transfer_call")
            .args_json(json!({ "receiver_id": self.receiver.id(), "amount": amount, "msg": msg }))
            .deposit(NearToken::from_yoctonear(1))
            .max_gas()
            .transact()
            .await?;
        Ok(record(&self.worker, res).await)
    }

    async fn balances(&self) -> anyhow::Result<(String, String)> {
        let of = |account: &near_workspaces::AccountId| {
            self.token.view("ft_balance_of").args_json(json!({ "account_id": account }))
        };
        Ok((of(self.alice.id()).await?.json()?, of(self.receiver.id()).await?.json()?))
    }
}

#[tokio::test]
async fn ft_transfer_call_resolves_and_refunds() -> anyhow::Result<()> {
    let env = setup().await?;

    // The receiver keeps all of it: resolves to the amount.
    let res = env.transfer_call("100", "keep").await?;
    assert!(res.is_success(), "{res:#?}");
    assert_eq!(res.json::<String>()?, "100");
    assert_eq!(env.balances().await?, ("900".into(), "100".into()));

    // It returns 30 as unused: 30 comes back.
    let res = env.transfer_call("100", "return:30").await?;
    assert_eq!(res.json::<String>()?, "70");
    assert_eq!(env.balances().await?, ("830".into(), "170".into()));

    // It reverts, or answers with something that isn't an amount: all of it
    // comes back.
    for msg in ["panic", "garbage"] {
        let res = env.transfer_call("100", msg).await?;
        assert_eq!(res.json::<String>()?, "0", "{msg}");
        assert_eq!(env.balances().await?, ("830".into(), "170".into()), "{msg}");
    }

    // The refund is logged as a NEP-300 transfer back.
    let res = env.transfer_call("10", "return:10").await?;
    assert!(
        res.logs().iter().any(|l| l.contains(r#""event":"ft_transfer""#) && l.contains(r#""memo":"refund""#)),
        "{:?}",
        res.logs()
    );
    Ok(())
}

#[tokio::test]
async fn ft_transfer_call_refuses_bad_requests() -> anyhow::Result<()> {
    let env = setup().await?;

    // `msg` is bounded at 4 KiB: a longer one is refused as the arguments
    // are read, before anything moves.
    let res = env.transfer_call("100", &"x".repeat(4097)).await?;
    assert!(res.is_failure(), "{res:#?}");
    assert!(failure_text(&res).contains("4096"), "{}", failure_text(&res));

    // Without the yoctoNEAR.
    let res = record(
        &env.worker,
        env.alice
            .call(env.token.id(), "ft_transfer_call")
            .args_json(json!({ "receiver_id": env.receiver.id(), "amount": "100", "msg": "keep" }))
            .max_gas()
            .transact()
            .await?,
    )
    .await;
    assert!(failure_text(&res).contains("1 yoctoNEAR"), "{}", failure_text(&res));
    assert_eq!(env.balances().await?, ("1000".into(), "0".into()));
    Ok(())
}

/// Wallets and dApps commonly attach 30 Tgas to `ft_transfer_call`: enough
/// for the flow even with a `msg` at its 4 KiB bound, since the entry
/// charges what it sends, not the bound's six bytes per byte of JSON.
#[tokio::test]
async fn ft_transfer_call_runs_on_30_tgas() -> anyhow::Result<()> {
    let env = setup().await?;
    for msg in ["return:1".to_string(), format!("return:1{}", " ".repeat(4096 - 9))] {
        let res = env
            .alice
            .call(env.token.id(), "ft_transfer_call")
            .args_json(json!({ "receiver_id": env.receiver.id(), "amount": "10", "msg": msg }))
            .deposit(NearToken::from_yoctonear(1))
            .gas(near_workspaces::types::Gas::from_tgas(30))
            .transact()
            .await?;
        let res = record(&env.worker, res).await;
        assert!(res.is_success() && res.receipt_failures().is_empty(), "{} bytes: {res:#?}", msg.len());
    }
    Ok(())
}
