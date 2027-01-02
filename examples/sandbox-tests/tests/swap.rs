//! End-to-end: atomic swaps between two of the example NEP-141 tokens. The
//! take is a flow in the swap's `ft_on_transfer`, itself awaited by the
//! token's `ft_transfer_call` flow.

mod common;

use common::{call, deploy_new, example_token, failure_text, ft_balance, ft_register, send, succeeded, view};
use near_flow_profile::Sandbox;
use near_kit::rpc::FinalExecutionOutcome;
use near_kit::{AccountId, Gas, NearToken, SigningNear};
use serde_json::{Value, json};

struct Env<'a> {
    sb: &'a Sandbox,
    swap: AccountId,
    /// Alice's token: she holds 1000.
    a: AccountId,
    /// Bob's: he holds 1000.
    b: AccountId,
    alice: SigningNear,
    bob: SigningNear,
    carol: SigningNear,
}

/// Alice and Bob registered with both tokens, and Carol with B only.
async fn setup(sb: &Sandbox) -> anyhow::Result<Env<'_>> {
    let (alice, bob, carol) =
        (sb.account("alice").await?, sb.account("bob").await?, sb.account("carol").await?);
    let swap = deploy_new(sb, "swap", "near-flow-example-swap").await?;
    let a = example_token(sb, "a", &alice, "1000").await?;
    let b = example_token(sb, "b", &bob, "1000").await?;
    for id in [&swap, bob.account_id()] {
        ft_register(&alice, &a, id).await?;
    }
    for id in [&swap, alice.account_id(), carol.account_id()] {
        ft_register(&bob, &b, id).await?;
    }
    Ok(Env { sb, swap, a, b, alice, bob, carol })
}

impl Env<'_> {
    /// `who` calls `method` on `contract` with `yocto` yoctoNEAR and `gas`
    /// Tgas (all it can, if `None`).
    async fn call(
        &self,
        who: &SigningNear,
        contract: &AccountId,
        method: &str,
        args: Value,
        yocto: u128,
        gas: Option<u64>,
    ) -> anyhow::Result<FinalExecutionOutcome> {
        let call = call(method, args).deposit(NearToken::from_yoctonear(yocto));
        let call = match gas {
            Some(tgas) => call.gas(Gas::from_tgas(tgas)),
            None => call,
        };
        send(who, contract, call).await
    }

    /// Alice offers 100 A for 50 B.
    async fn make(&self) -> anyhow::Result<()> {
        let msg = json!({ "make": { "want_token": self.b, "want_amount": "50" } }).to_string();
        let args = json!({ "receiver_id": self.swap, "amount": "100", "msg": msg });
        let res = self.call(&self.alice, &self.a, "ft_transfer_call", args, 1, None).await?;
        assert_eq!(res.json::<String>()?, "100", "kept: {res:#?}");
        Ok(())
    }

    /// `taker` sends 50 B to take offer `id`, attaching `gas` Tgas.
    async fn take(
        &self,
        taker: &SigningNear,
        id: u64,
        gas: Option<u64>,
    ) -> anyhow::Result<FinalExecutionOutcome> {
        let msg = json!({ "take": { "offer_id": id } }).to_string();
        let args = json!({ "receiver_id": self.swap, "amount": "50", "msg": msg });
        self.call(taker, &self.b, "ft_transfer_call", args, 1, gas).await
    }

    async fn balance(&self, token: &AccountId, account: &AccountId) -> anyhow::Result<u128> {
        ft_balance(self.sb, token, account).await
    }

    /// (Alice's A, Alice's B, Bob's A, Bob's B, the swap's A, the swap's B).
    async fn balances(&self) -> anyhow::Result<[u128; 6]> {
        let (alice, bob) = (self.alice.account_id(), self.bob.account_id());
        Ok([
            self.balance(&self.a, alice).await?,
            self.balance(&self.b, alice).await?,
            self.balance(&self.a, bob).await?,
            self.balance(&self.b, bob).await?,
            self.balance(&self.a, &self.swap).await?,
            self.balance(&self.b, &self.swap).await?,
        ])
    }

    async fn offer(&self, id: u64) -> anyhow::Result<Value> {
        view(self.sb, &self.swap, "get_offer", json!({ "offer_id": id })).await
    }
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
        assert_eq!(env.balance(&env.b, env.bob.account_id()).await?, 950);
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
        let pay_carol = json!({ "receiver_id": env.carol.account_id(), "amount": "100" });
        assert!(succeeded(&env.call(&env.bob, &env.b, "ft_transfer", pay_carol, 1, None).await?));
        let res = env.take(&env.carol, 0, None).await?;
        assert_eq!(res.json::<String>()?, "0", "none used: {res:#?}");
        assert_eq!(env.balance(&env.b, env.carol.account_id()).await?, 100);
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
        assert!(succeeded(&env.call(&env.alice, &env.b, "storage_unregister", json!({}), 1, None).await?));

        let res = env.take(&env.bob, 0, None).await?;
        assert_eq!(res.json::<String>()?, "50", "used: {res:#?}");
        let args = json!({ "account_id": env.alice.account_id(), "token": env.b });
        let held: String = view(sb, &env.swap, "claimable", args).await?;
        assert_eq!(held, "50");
        assert_eq!(env.balance(&env.a, env.bob.account_id()).await?, 100);

        ft_register(&env.alice, &env.b, env.alice.account_id()).await?;
        let res = env.call(&env.alice, &env.swap, "claim", json!({ "token": env.b }), 0, None).await?;
        assert!(succeeded(&res), "{res:#?}");
        assert_eq!(env.balance(&env.b, env.alice.account_id()).await?, 50);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn the_maker_cancels() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let env = setup(sb).await?;
        env.make().await?;
        let cancel = |who| env.call(who, &env.swap, "cancel", json!({ "offer_id": 0 }), 1, None);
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
