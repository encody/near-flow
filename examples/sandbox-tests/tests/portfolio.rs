//! End-to-end: the portfolio reads an account's balances in two example
//! NEP-141 tokens, an account that doesn't exist and a contract that isn't a
//! token, all in one `join_all`.

mod common;

use common::{account, deploy, example_token, ft_register, record};
use near_workspaces::types::{Gas, NearToken};
use serde_json::{json, Value};

#[tokio::test]
async fn holdings_reads_every_token_at_once() -> anyhow::Result<()> {
    let worker = near_workspaces::sandbox().await?;
    let (alice, bob) = (account(&worker, "alice").await?, account(&worker, "bob").await?);
    let portfolio = deploy(&worker, "portfolio", "near-flow-example-portfolio").await?;
    portfolio.call("new").transact().await?.into_result()?;
    let a = example_token(&worker, "a", &alice, "1000").await?;
    let b = example_token(&worker, "b", &bob, "500").await?;
    ft_register(&bob, &b, alice.id()).await?;
    bob.call(b.id(), "ft_transfer")
        .args_json(json!({ "receiver_id": alice.id(), "amount": "20" }))
        .deposit(NearToken::from_yoctonear(1))
        .transact()
        .await?
        .into_result()?;

    let missing = format!("missing.{}", worker.root_account()?.id());
    let tokens = json!([a.id(), b.id(), missing, portfolio.id()]);
    let res = record(
        &worker,
        bob.call(portfolio.id(), "holdings")
            .args_json(json!({ "account_id": alice.id(), "tokens": tokens }))
            .max_gas()
            .transact()
            .await?,
    )
    .await;
    let holdings: Value = res.clone().json()?;
    assert_eq!(
        holdings,
        json!([
            { "token": a.id(), "balance": "1000" },
            { "token": b.id(), "balance": "20" },
            { "token": missing, "balance": null },
            { "token": portfolio.id(), "balance": null },
        ]),
        "{res:#?}"
    );
    Ok(())
}

/// The budget covers sixteen reads however many are asked for: about 54
/// Tgas, so 60 is enough. Seventeen don't deserialize, so nothing is read.
#[tokio::test]
async fn sixteen_reads_run_on_60_tgas() -> anyhow::Result<()> {
    let worker = near_workspaces::sandbox().await?;
    let alice = account(&worker, "alice").await?;
    let portfolio = deploy(&worker, "portfolio", "near-flow-example-portfolio").await?;
    portfolio.call("new").transact().await?.into_result()?;
    let a = example_token(&worker, "a", &alice, "1000").await?;
    let tokens: Vec<_> = (0..16).map(|_| a.id().clone()).collect();
    let res = record(
        &worker,
        alice
            .call(portfolio.id(), "holdings")
            .args_json(json!({ "account_id": alice.id(), "tokens": tokens }))
            .gas(Gas::from_tgas(60))
            .transact()
            .await?,
    )
    .await;
    let holdings: Vec<Value> = res.clone().json()?;
    assert_eq!(holdings.len(), 16, "{res:#?}");
    assert!(holdings.iter().all(|h| h["balance"] == "1000"));

    let tokens: Vec<_> = (0..17).map(|_| a.id().clone()).collect();
    let res = alice
        .call(portfolio.id(), "holdings")
        .args_json(json!({ "account_id": alice.id(), "tokens": tokens }))
        .gas(Gas::from_tgas(60))
        .transact()
        .await?;
    let err = format!("{:?}", res.into_result().expect_err("seventeen tokens"));
    assert!(err.contains("17 items, more than the 16 allowed"), "{err}");
    Ok(())
}
