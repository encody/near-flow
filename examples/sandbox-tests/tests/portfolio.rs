//! End-to-end: the portfolio reads an account's balances in two example
//! NEP-141 tokens, an account that doesn't exist and a contract that isn't a
//! token, all in one `join_all`.

mod common;

use common::{call, deploy_new, example_token, ft_register, send};
use near_kit::{Gas, NearToken};
use serde_json::{Value, json};

#[tokio::test]
async fn holdings_reads_every_token_at_once() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let (alice, bob) = (sb.account("alice").await?, sb.account("bob").await?);
        let portfolio = deploy_new(sb, "portfolio", "near-flow-example-portfolio").await?;
        let a = example_token(sb, "a", &alice, "1000").await?;
        let b = example_token(sb, "b", &bob, "500").await?;
        ft_register(&bob, &b, alice.account_id()).await?;
        let transfer = call("ft_transfer", json!({ "receiver_id": alice.account_id(), "amount": "20" }));
        send(&bob, &b, transfer.deposit(NearToken::from_yoctonear(1))).await?.result()?;

        let missing = format!("missing.{}", sb.root().account_id());
        let tokens = json!([a, b, missing, portfolio]);
        let args = json!({ "account_id": alice.account_id(), "tokens": tokens });
        let res = send(&bob, &portfolio, call("holdings", args)).await?;
        let holdings: Value = res.json()?;
        assert_eq!(
            holdings,
            json!([
                { "token": a, "balance": "1000" },
                { "token": b, "balance": "20" },
                { "token": missing, "balance": null },
                { "token": portfolio, "balance": null },
            ]),
            "{res:#?}"
        );
        Ok(())
    })
    .await
}

/// The budget covers sixteen reads however many are asked for: about 54
/// Tgas, so 60 is enough. Seventeen don't deserialize, so nothing is read.
#[tokio::test]
async fn sixteen_reads_run_on_60_tgas() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let alice = sb.account("alice").await?;
        let portfolio = deploy_new(sb, "portfolio", "near-flow-example-portfolio").await?;
        let a = example_token(sb, "a", &alice, "1000").await?;
        let holdings = |n: usize| {
            let args = json!({ "account_id": alice.account_id(), "tokens": vec![&a; n] });
            send(&alice, &portfolio, call("holdings", args).gas(Gas::from_tgas(60)))
        };

        let res = holdings(16).await?;
        let read: Vec<Value> = res.json()?;
        assert_eq!(read.len(), 16, "{res:#?}");
        assert!(read.iter().all(|h| h["balance"] == "1000"));

        let err = format!("{:?}", holdings(17).await?.result().expect_err("seventeen tokens"));
        assert!(err.contains("17 items, more than the 16 allowed"), "{err}");
        Ok(())
    })
    .await
}
