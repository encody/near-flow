# borsh-bounded

Borsh types whose largest encoding is known at compile time.

`MaxBorshSize::MAX_BORSH_SIZE` is the most bytes `borsh::to_vec` can return for any value of a
type. Fixed-size types implement it directly; collections get it from a capacity in their type:
`BoundedVec<T, N>`, `BoundedString<N>`, `BoundedBTreeMap<K, V, N>` and `BoundedBTreeSet<T, N>`
encode exactly like `Vec`, `String`, `BTreeMap` and `BTreeSet` (in Borsh and serde), and refuse
more than their capacity when built or decoded. `#[derive(MaxBorshSize)]` covers your own structs
and enums.

```rust,ignore
use borsh_bounded::{BoundedString, BoundedVec, MaxBorshSize};

#[derive(BorshSerialize, BorshDeserialize, MaxBorshSize)]
struct Order {
    id: u64,
    tags: BoundedVec<BoundedString<32>, 8>,
}

const _: () = assert!(Order::MAX_BORSH_SIZE <= 1024);
```

Features: `serde` (default) for serde's traits and `MaxJsonLen`, the same bound for serde_json's
compact encoding; `schemars` for `JsonSchema`; `schema` for borsh's `BorshSchema`; `near-sdk` for
near-sdk's types.

Built for [near-flow](https://crates.io/crates/near-flow), which checks at compile time that what a
flow carries across an `.await` fits, but usable on its own.
