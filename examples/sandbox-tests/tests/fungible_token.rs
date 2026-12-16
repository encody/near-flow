//! End-to-end: the example NEP-141 token's `ft_transfer_call` flow, with a
//! receiver that keeps, returns or reverts as its `msg` says.

mod common;

use common::{example_token, failure_text, ft_balance, ft_register};
use near_flow_profile::Sandbox;
use near_workspaces::result::ExecutionFinalResult;
use near_workspaces::types::NearToken;
use near_workspaces::{Account, Contract};
use serde_json::json;

struct Env {
    token: Contract,
    receiver: Contract,
    alice: Account,
}

/// Alice holds 1000; the receiver is registered.
async fn setup(sb: &Sandbox) -> anyhow::Result<Env> {
    let alice = sb.account("alice").await?;
    let token = example_token(sb, "token", &alice, "1000").await?;
    let receiver = sb.deploy("receiver", "near-flow-example-mock-receiver").await?;
    ft_register(&alice, &token, receiver.id()).await?;
    Ok(Env { token, receiver, alice })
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
        Ok(res)
    }

    async fn balances(&self) -> anyhow::Result<(u128, u128)> {
        Ok((
            ft_balance(&self.token, self.alice.id()).await?,
            ft_balance(&self.token, self.receiver.id()).await?,
        ))
    }
}

#[tokio::test]
async fn ft_transfer_call_resolves_and_refunds() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let env = setup(sb).await?;

        // The receiver keeps all of it: resolves to the amount.
        let res = env.transfer_call("100", "keep").await?;
        assert!(res.is_success(), "{res:#?}");
        assert_eq!(res.json::<String>()?, "100");
        assert_eq!(env.balances().await?, (900, 100));

        // It returns 30 as unused: 30 comes back.
        let res = env.transfer_call("100", "return:30").await?;
        assert_eq!(res.json::<String>()?, "70");
        assert_eq!(env.balances().await?, (830, 170));

        // It reverts, or answers with something that isn't an amount: all of it
        // comes back.
        for msg in ["panic", "garbage"] {
            let res = env.transfer_call("100", msg).await?;
            assert_eq!(res.json::<String>()?, "0", "{msg}");
            assert_eq!(env.balances().await?, (830, 170), "{msg}");
        }

        // The refund is logged as a NEP-300 transfer back.
        let res = env.transfer_call("10", "return:10").await?;
        assert!(
            res.logs()
                .iter()
                .any(|l| l.contains(r#""event":"ft_transfer""#) && l.contains(r#""memo":"refund""#)),
            "{:?}",
            res.logs()
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn ft_transfer_call_refuses_bad_requests() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let env = setup(sb).await?;

        // `msg` is bounded at 4 KiB: a longer one is refused as the arguments
        // are read, before anything moves.
        let res = env.transfer_call("100", &"x".repeat(4097)).await?;
        assert!(res.is_failure(), "{res:#?}");
        assert!(failure_text(&res).contains("4096"), "{}", failure_text(&res));

        // Without the yoctoNEAR.
        let res = env
            .alice
            .call(env.token.id(), "ft_transfer_call")
            .args_json(json!({ "receiver_id": env.receiver.id(), "amount": "100", "msg": "keep" }))
            .max_gas()
            .transact()
            .await?;
        assert!(failure_text(&res).contains("1 yoctoNEAR"), "{}", failure_text(&res));
        assert_eq!(env.balances().await?, (1000, 0));
        Ok(())
    })
    .await
}

/// Wallets and dApps commonly attach 30 Tgas to `ft_transfer_call`: enough
/// for the flow even with a `msg` at its 4 KiB bound, since the entry
/// charges what it sends, not the bound's six bytes per byte of JSON.
#[tokio::test]
async fn ft_transfer_call_runs_on_30_tgas() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let env = setup(sb).await?;
        for msg in ["return:1".to_string(), format!("return:1{}", " ".repeat(4096 - 9))] {
            let res = env
                .alice
                .call(env.token.id(), "ft_transfer_call")
                .args_json(json!({ "receiver_id": env.receiver.id(), "amount": "10", "msg": msg }))
                .deposit(NearToken::from_yoctonear(1))
                .gas(near_workspaces::types::Gas::from_tgas(30))
                .transact()
                .await?;
            assert!(res.is_success() && res.receipt_failures().is_empty(), "{} bytes: {res:#?}", msg.len());
        }
        Ok(())
    })
    .await
}
