//! End-to-end: the example NEP-141 token's `ft_transfer_call` flow, with a
//! receiver that keeps, returns or reverts as its `msg` says.

mod common;

use common::{call, example_token, failure_text, ft_balance, ft_register, send, succeeded};
use near_flow_profile::Sandbox;
use near_kit::rpc::FinalExecutionOutcome;
use near_kit::transaction::FunctionCall;
use near_kit::{AccountId, Gas, NearToken, SigningNear};
use serde_json::json;

struct Env<'a> {
    sb: &'a Sandbox,
    token: AccountId,
    receiver: AccountId,
    alice: SigningNear,
}

/// Alice holds 1000; the receiver is registered.
async fn setup(sb: &Sandbox) -> anyhow::Result<Env<'_>> {
    let alice = sb.account("alice").await?;
    let token = example_token(sb, "token", &alice, "1000").await?;
    let receiver = sb.deploy("receiver", "near-flow-example-mock-receiver").await?.account_id().clone();
    ft_register(&alice, &token, &receiver).await?;
    Ok(Env { sb, token, receiver, alice })
}

impl Env<'_> {
    /// `ft_transfer_call` of `amount` with `msg`, without its yoctoNEAR.
    fn transfer_call(&self, amount: &str, msg: &str) -> FunctionCall {
        call("ft_transfer_call", json!({ "receiver_id": self.receiver, "amount": amount, "msg": msg }))
    }

    async fn send(&self, call: FunctionCall) -> anyhow::Result<FinalExecutionOutcome> {
        send(&self.alice, &self.token, call).await
    }

    /// Alice's `ft_transfer_call` of `amount` with `msg`.
    async fn transfer(&self, amount: &str, msg: &str) -> anyhow::Result<FinalExecutionOutcome> {
        self.send(self.transfer_call(amount, msg).deposit(NearToken::from_yoctonear(1))).await
    }

    async fn balances(&self) -> anyhow::Result<(u128, u128)> {
        Ok((
            ft_balance(self.sb, &self.token, self.alice.account_id()).await?,
            ft_balance(self.sb, &self.token, &self.receiver).await?,
        ))
    }
}

#[tokio::test]
async fn ft_transfer_call_resolves_and_refunds() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let env = setup(sb).await?;

        // The receiver keeps all of it: resolves to the amount.
        let res = env.transfer("100", "keep").await?;
        assert!(res.is_success(), "{res:#?}");
        assert_eq!(res.json::<String>()?, "100");
        assert_eq!(env.balances().await?, (900, 100));

        // It returns 30 as unused: 30 comes back.
        let res = env.transfer("100", "return:30").await?;
        assert_eq!(res.json::<String>()?, "70");
        assert_eq!(env.balances().await?, (830, 170));

        // It reverts, or answers with something that isn't an amount: all of it
        // comes back.
        for msg in ["panic", "garbage"] {
            let res = env.transfer("100", msg).await?;
            assert_eq!(res.json::<String>()?, "0", "{msg}");
            assert_eq!(env.balances().await?, (830, 170), "{msg}");
        }

        // The refund is logged as a NEP-300 transfer back.
        let res = env.transfer("10", "return:10").await?;
        assert!(
            res.logs().any(|l| l.contains(r#""event":"ft_transfer""#) && l.contains(r#""memo":"refund""#)),
            "{:?}",
            res.logs().collect::<Vec<_>>()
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
        let res = env.transfer("100", &"x".repeat(4097)).await?;
        assert!(res.is_failure(), "{res:#?}");
        assert!(failure_text(&res).contains("4096"), "{}", failure_text(&res));

        // Without the yoctoNEAR.
        let res = env.send(env.transfer_call("100", "keep")).await?;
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
            let call = env.transfer_call("10", &msg).deposit(NearToken::from_yoctonear(1));
            let res = env.send(call.gas(Gas::from_tgas(30))).await?;
            assert!(succeeded(&res), "{} bytes: {res:#?}", msg.len());
        }
        Ok(())
    })
    .await
}
