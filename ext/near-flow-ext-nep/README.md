# near-flow-ext-nep

[near-flow](https://crates.io/crates/near-flow) interfaces for NEAR's token and storage NEPs, so a
flow can `.await` a standard contract without declaring the interface itself: NEP-141 fungible
tokens (with NEP-148 metadata), NEP-145 storage management, NEP-171 non-fungible tokens (with
NEP-177, 178, 181 and 199) and NEP-245 multi tokens. Arguments and results use bounded types, so
their sizes are known to the gas budget.

```rust,ignore
use near_flow_ext_nep::ft::ext_ft_core as ext_ft;

let balance = ext_ft::ext_awaitable(token).ft_balance_of(account_id).await;
```
