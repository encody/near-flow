//! End-to-end: atomic swaps between two of the example NEP-141 tokens. The
//! take is a flow in the swap's `ft_on_transfer`, itself awaited by the
//! token's `ft_transfer_call` flow.

mod common;

use common::{example_token, failure_text, ft_balance, ft_register};
use near_flow_profile::Sandbox;
use near_workspaces::result::ExecutionFinalResult;
use near_workspaces::types::NearToken;
use near_workspaces::{Account, AccountId, Contract};
use serde_json::{json, Value};

struct Env {
    swap: Contract,
    /// Alice's token: she holds 1000.
    a: Contract,
    /// Bob's: he holds 1000.
    b: Contract,
    alice: Account,
    bob: Account,
    carol: Account,
}

/// Alice and Bob registered with both tokens, and Carol with B only.
async fn setup(sb: &Sandbox) -> anyhow::Result<Env> {
    let (alice, bob, carol) =
        (sb.account("alice").await?, sb.account("bob").await?, sb.account("carol").await?);
    let swap = sb.deploy("swap", "near-flow-example-swap").await?;
    swap.call("new").transact().await?.into_result()?;
    let a = example_token(sb, "a", &alice, "1000").await?;
    let b = example_token(sb, "b", &bob, "1000").await?;
    for id in [swap.id(), bob.id()] {
        ft_register(&alice, &a, id).await?;
    }
    for id in [swap.id(), alice.id(), carol.id()] {
        ft_register(&bob, &b, id).await?;
    }
    Ok(Env { swap, a, b, alice, bob, carol })
}

impl Env {
    /// `who` calls `method` on `contract` with `yocto` yoctoNEAR and `gas`
    /// Tgas (all it can, if `None`).
    async fn call(
        &self,
        who: &Account,
        contract: &AccountId,
        method: &str,
        args: Value,
        yocto: u128,
        gas: Option<u64>,
    ) -> anyhow::Result<ExecutionFinalResult> {
        let call = who.call(contract, method).args_json(args).deposit(NearToken::from_yoctonear(yocto));
        let call = match gas {
            Some(tgas) => call.gas(near_workspaces::types::Gas::from_tgas(tgas)),
            None => call.max_gas(),
        };
        Ok(call.transact().await?)
    }

    /// Alice offers 100 A for 50 B.
    async fn make(&self) -> anyhow::Result<()> {
        let msg = json!({ "make": { "want_token": self.b.id(), "want_amount": "50" } }).to_string();
        let args = json!({ "receiver_id": self.swap.id(), "amount": "100", "msg": msg });
        let res = self.call(&self.alice, self.a.id(), "ft_transfer_call", args, 1, None).await?;
        assert_eq!(res.clone().json::<String>()?, "100", "kept: {res:#?}");
        Ok(())
    }

    /// `taker` sends 50 B to take offer `id`, attaching `gas` Tgas.
    async fn take(&self, taker: &Account, id: u64, gas: Option<u64>) -> anyhow::Result<ExecutionFinalResult> {
        let msg = json!({ "take": { "offer_id": id } }).to_string();
        let args = json!({ "receiver_id": self.swap.id(), "amount": "50", "msg": msg });
        self.call(taker, self.b.id(), "ft_transfer_call", args, 1, gas).await
    }

    /// (Alice's A, Alice's B, Bob's A, Bob's B, the swap's A, the swap's B).
    async fn balances(&self) -> anyhow::Result<[u128; 6]> {
        Ok([
            ft_balance(&self.a, self.alice.id()).await?,
            ft_balance(&self.b, self.alice.id()).await?,
            ft_balance(&self.a, self.bob.id()).await?,
            ft_balance(&self.b, self.bob.id()).await?,
            ft_balance(&self.a, self.swap.id()).await?,
            ft_balance(&self.b, self.swap.id()).await?,
        ])
    }

    async fn offer(&self, id: u64) -> anyhow::Result<Value> {
        Ok(self.swap.view("get_offer").args_json(json!({ "offer_id": id })).await?.json()?)
    }
}

fn succeeded(res: &ExecutionFinalResult) -> bool {
    res.is_success() && res.receipt_failures().is_empty()
}

#[tokio::test]
async fn a_swap_pays_both_sides() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let env = setup(sb).await?;
        env.make().await?;
        assert_eq!(env.balances().await?, [900, 0, 0, 1000, 100, 0]);

        let res = env.take(&env.bob, 0, None).await?;
        assert!(succeeded(&res), "{res:#?}");
        assert_eq!(res.json::<String>()?, "50", "used");
        assert_eq!(env.balances().await?, [900, 50, 100, 950, 0, 0]);
        assert_eq!(env.offer(0).await?, Value::Null);

        // Taken: a second take is refunded.
        let res = env.take(&env.bob, 0, None).await?;
        assert_eq!(res.json::<String>()?, "0", "none used");
        assert_eq!(ft_balance(&env.b, env.bob.id()).await?, 950);
        Ok(())
    })
    .await
}

/// Carol isn't registered with token A, so paying her reverts: the offer
/// stands and token B refunds her payment.
#[tokio::test]
async fn a_taker_who_cant_be_paid_is_refunded() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let env = setup(sb).await?;
        env.make().await?;
        let pay_carol = json!({ "receiver_id": env.carol.id(), "amount": "100" });
        assert!(succeeded(&env.call(&env.bob, env.b.id(), "ft_transfer", pay_carol, 1, None).await?));
        let res = env.take(&env.carol, 0, None).await?;
        assert_eq!(res.clone().json::<String>()?, "0", "none used: {res:#?}");
        assert_eq!(ft_balance(&env.b, env.carol.id()).await?, 100);
        assert_eq!(env.offer(0).await?["give_amount"], "100");
        assert_eq!(env.balances().await?, [900, 0, 0, 900, 100, 0]);
        Ok(())
    })
    .await
}

/// Alice unregisters from token B before her offer is taken: Bob is paid,
/// and her 50 B are kept for her to claim once she registers again.
#[tokio::test]
async fn a_maker_who_cant_be_paid_claims_later() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let env = setup(sb).await?;
        env.make().await?;
        assert!(succeeded(
            &env.call(&env.alice, env.b.id(), "storage_unregister", json!({}), 1, None).await?
        ));

        let res = env.take(&env.bob, 0, None).await?;
        assert_eq!(res.clone().json::<String>()?, "50", "used: {res:#?}");
        let held: String = env
            .swap
            .view("claimable")
            .args_json(json!({ "account_id": env.alice.id(), "token": env.b.id() }))
            .await?
            .json()?;
        assert_eq!(held, "50");
        assert_eq!(ft_balance(&env.a, env.bob.id()).await?, 100);

        ft_register(&env.alice, &env.b, env.alice.id()).await?;
        let res =
            env.call(&env.alice, env.swap.id(), "claim", json!({ "token": env.b.id() }), 0, None).await?;
        assert!(succeeded(&res), "{res:#?}");
        assert_eq!(ft_balance(&env.b, env.alice.id()).await?, 50);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn the_maker_cancels() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let env = setup(sb).await?;
        env.make().await?;
        let cancel = |who| env.call(who, env.swap.id(), "cancel", json!({ "offer_id": 0 }), 1, None);
        let res = cancel(&env.bob).await?;
        assert!(failure_text(&res).contains("NotTheMaker"), "{res:#?}");

        let res = cancel(&env.alice).await?;
        assert!(succeeded(&res), "{res:#?}");
        assert_eq!(env.balances().await?, [1000, 0, 0, 1000, 0, 0]);
        assert_eq!(env.offer(0).await?, Value::Null);
        Ok(())
    })
    .await
}

/// The token passes on whatever the taker attached beyond its own budget
/// (about 15 Tgas), and a take needs about 22 more. With too little, the
/// swap's flow fails at its entry, before anything happens: the token
/// refunds the taker and the offer stands.
#[tokio::test]
async fn a_take_with_too_little_gas_is_refunded() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let env = setup(sb).await?;
        env.make().await?;
        let res = env.take(&env.bob, 0, Some(30)).await?;
        assert!(failure_text(&res).contains("flow `ft_on_transfer` needs at least"), "{res:#?}");
        assert_eq!(res.json::<String>()?, "0", "none used");
        assert_eq!(env.balances().await?, [900, 0, 0, 1000, 100, 0]);
        assert_eq!(env.offer(0).await?["give_amount"], "100");
        Ok(())
    })
    .await
}
