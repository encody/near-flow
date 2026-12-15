# near-flow

Cross-contract calls on NEAR, written as `async fn`s. The `#[near_flow::flow]` macro splits a
flow at each `.await`, carries its locals across, and generates the callbacks; each flow gets a
gas budget for its most expensive path, measured by `cargo near-flow profile` and checked when
the flow starts.

```toml
[dependencies]
near-sdk = "5.30"
near-flow = "0.1"

[dev-dependencies]
near-flow = { version = "0.1", features = ["tester"] }
```

```rust,ignore
#[near_flow::flow]
#[near]
impl Exchange {
    pub async fn withdraw(&mut self, token: AccountId, amount: U128) -> Result<U128, WithdrawError> {
        let user = env::predecessor_account_id();
        self.debit(&user, &token, amount.0)?;
        let Ok(_) = ext_ft::ext_awaitable(token.clone())
            .ft_transfer(user.clone(), amount, None)
            .deposit(ONE_YOCTO)
            .await
        else {
            self.credit(&user, &token, amount.0); // reverted: refund
            return Err(WithdrawError::TransferFailed);
        };
        Ok(amount)
    }
}
```

See the [repository](https://github.com/encody/near-flow) for the guide, the gas model and examples.
