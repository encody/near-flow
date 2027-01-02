# Getting started

From an empty directory to a deployed flow, in the order you'll need each piece.
[`starter/`](../starter) is where this walkthrough ends up: copy it to skip the setup, and
come back here for steps 6 to 9.

## 1. Install

- [Rust](https://rustup.rs), and [cargo-near](https://github.com/near/cargo-near#installation).
  Install the cargo-near version your CI uses (0.24.0 in `cargo near new`'s workflows): it
  builds the Wasm that profiling measures, and `flow-gas.lock` records it.
- `cargo install cargo-near-flow`, the same 0.x version as the `near-flow` you depend on.
- Docker, only for reproducible builds (step 8).

## 2. Create the project

```bash
cargo near new my-flow
cd my-flow
```

Replace the template's dependencies, and delete its `tests/test_basics.rs`, which uses the
dev-dependencies removed here:

```toml
[dependencies]
near-sdk = "5.33"
near-flow = "0.1"

[dev-dependencies]
near-sdk = { version = "5.33", features = ["unit-testing"] }
near-flow = { version = "0.1", features = ["tester"] }
near-flow-profile = { version = "0.1", features = ["sandbox"] }
near-kit = "0.35"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
anyhow = "1"
serde_json = "1"
```

## 3. Write a flow

`src/lib.rs`: a counter whose `double` reads the count with a cross-contract call, to
itself so that one deployment is enough, and then adds it.

```rust
use near_sdk::{PanicOnDefault, env, near};

#[near_flow::ext(ext_counter)]
pub trait Counter {
    fn get(&self) -> u64;
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct Contract {
    count: u64,
}

#[near_flow::flow]
#[near]
impl Contract {
    #[init]
    pub fn new() -> Self {
        Self { count: 0 }
    }

    pub fn get(&self) -> u64 {
        self.count
    }

    pub fn increment(&mut self) {
        self.count += 1;
    }

    pub async fn double(&mut self) -> Option<u64> {
        let Ok(Ok(count)) = ext_counter::ext_awaitable(env::current_account_id()).get().await else {
            return None;
        };
        self.count += count;
        Some(self.count)
    }
}
```

- `#[near_flow::flow]` goes above `#[near]`. Only `async` methods become flows; the rest stay
  plain near-sdk methods.
- `#[near_flow::ext]` declares an interface, in place of near-sdk's `#[ext_contract]`, and
  `ext_awaitable(account)` makes calls you can `.await`.
- An awaited call returns `Result<Result<T, Unreadable>, Reverted>`. What you do when it
  failed, here `return None`, commits like any other code.
- Other transactions run while the call is in flight, and there are no locks. `double` adds
  to the count as it is when the result arrives, rather than setting it to `count * 2`,
  which would lose an `increment` made in the meantime.

The [guide](guide.md) has the rest of the API: `join!`, forwarding, loops and the rules.

## 4. Unit tests

`FlowTester` runs a flow off-chain, one step at a time, and lets you decide what each call
returns and what runs in between:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use near_flow::FlowTester;

    #[test]
    fn an_increment_during_the_call_is_kept() {
        let mut contract = Contract::new();
        contract.increment();
        let mut t = FlowTester::new(contract);
        let run = t.start(|c| c.double());
        t.interleave(|c| c.increment()); // lands while the call is in flight
        run.resolve(0, Ok(near_sdk::serde_json::json!(1)));
        t.settle();
        assert_eq!(run.result::<Option<u64>>(), Some(Some(3)));
    }
}
```

`cargo test --lib` runs them. Until you profile (step 6), the build warns that `double` has no
measured gas. That's expected.

## 5. Sandbox tests

`tests/sandbox.rs` deploys the contract to a local sandbox node. Under
`cargo near-flow profile`, this is the test that measures the flow's gas:

```rust
use near_kit::Gas;
use near_kit::transaction::FunctionCall;
use serde_json::json;

#[tokio::test]
async fn double_doubles_the_count() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let counter = sb.deploy("counter", "my-flow").await?;
        let id = counter.account_id().clone();
        let call = |method: &str| FunctionCall::new(method).args(json!({})).gas(Gas::from_tgas(300));
        for method in ["new", "increment", "increment", "increment"] {
            counter.transaction(id.clone()).add_action(call(method)).await?.result()?;
        }
        let res = counter.transaction(id.clone()).add_action(call("double")).await?;
        assert_eq!(res.json::<Option<u64>>()?, Some(6));
        anyhow::Ok(())
    })
    .await
}
```

- `sb.deploy("counter", "my-flow")` builds the package with `cargo near build` and deploys
  it to a fixed account name. `sb.account("alice")` creates an account. Fixed names keep the
  measured gas stable.
- **Attach gas explicitly.** near-kit's default is 30 Tgas, less than many flows need, and a
  flow refuses a call with too little gas before it does anything.
- The first run downloads the sandbox node, which fails to start if the hard open-file
  limit is below 65535.

## 6. Profile

```bash
cargo near-flow profile
```

This runs your tests, measures every receipt the flow creates, and writes `flow-gas.lock`
next to `Cargo.toml`. **Commit it:** the Wasm build reads the flow's gas from it. Until the
file exists, the sandbox test fails, saying to run this command.

Profile again whenever you change a flow. A build whose flow changed since it was profiled
fails instead of guessing. `cargo near-flow budget` shows how much gas each flow needs
(`double` needs about 12 Tgas), and `cargo near-flow budget double` shows what that's made
of. How profiling works, and what to do for worst cases your tests can't reach, is in
[gas.md](gas.md).

## 7. CI

In the template's `.github/workflows/test.yml`, replace the `cargo test` step with:

```yaml
      - name: Install cargo-near-flow
        run: |
          version=$(cargo metadata --format-version 1 --locked | jq -r '.packages[] | select(.name == "near-flow") | .version')
          cargo install --locked "cargo-near-flow@$version"
      - name: Test, and check flow-gas.lock
        run: cargo near-flow profile --check
```

`--check` runs the same tests and writes nothing. It fails when a measurement outgrew its
bound, or when CI's cargo-near or Rust isn't the one that wrote the lockfile. Keep the
template's cargo-near install step before these.

## 8. Build for release

The release Wasm has to be built the way the profiled one was: the same Rust compiler and
`cargo near build`.

**Reproducible builds,** which the template's deploy workflows use, run in a Docker image
with its own Rust, whatever `rust-toolchain.toml` says. The template's image
(`sourcescan/cargo-near:0.22.0-rust-1.99.1`) has Rust 1.99.1, and its `rust-toolchain.toml`
pins 1.95.0. So set the channel to the image's Rust and profile again:

```toml
[toolchain]
channel = "1.99.1"
```

Then, with everything committed:

```bash
cargo near build reproducible-wasm
cargo near-flow check-wasm target/near/my_flow.wasm
```

`check-wasm` fails if the release Wasm is larger than the profiled one, or was built by
another Rust compiler. Either would use other gas than the lockfile promises.

For a quick local build, `cargo near build non-reproducible-wasm` uses your own toolchain.

## 9. Deploy and call

```bash
cargo near deploy build-reproducible-wasm <account> \
  with-init-call new json-args '{}' prepaid-gas '30 Tgas' attached-deposit '0 NEAR' \
  network-config testnet sign-with-keychain send
```

(`cargo near deploy` with no arguments asks for each part.) Call the flow with at least its
budget attached, for example with [near CLI](https://github.com/near/near-cli-rs):

```bash
near contract call-function as-transaction <account> double json-args '{}' \
  prepaid-gas '30 Tgas' attached-deposit '0 NEAR' \
  sign-as <your-account> network-config testnet sign-with-keychain send
```

A call with less gas than the budget fails at once, before anything changes, with
"near-flow: flow `double` needs at least … of prepaid gas".

## Next

- [Guide](guide.md): the whole API, and the rules a flow follows
- [Gas](gas.md): budgets, profiling and gas settings
- [Testing](testing.md): `FlowTester` and sandbox tests in depth
- [Production](production.md) and [Upgrades](upgrades.md), before mainnet
