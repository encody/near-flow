//! The sandbox runner: [`sandbox`] runs a test on a fresh sandbox node,
//! where [`Sandbox::deploy`] builds contracts with `cargo near build` and
//! deploys them at fixed names. Under `cargo near-flow profile`, it records
//! every receipt the node ran.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};

use futures_util::FutureExt;
use near_kit::protocol::Action;
use near_kit::rpc::{BlockReference, Finality, TxExecutionStatus};
use near_kit::signer::{InMemorySigner, SecretKey};
use near_kit::{AccountId, CryptoHash, Near, NearToken, SigningNear};
use serde::Deserialize;

use crate::{
    append, observe, profiling, Measured, Observation, Receipt, CONTRACT_FEATURE, FILE_NAME, OUT_ENV,
};

/// Runs `body` on a fresh sandbox node.
///
/// Under `cargo near-flow profile`, it first checks that the node charges
/// the fees near-flow's bounds assume, and once `body` is done, records
/// every transaction the node ran, even when `body` failed or panicked: a
/// failed receipt's logs still say what its settings asked for; if
/// recording fails too, `body`'s failure is the one returned. Otherwise it
/// only runs `body`.
///
/// The node is an archival one, so that it keeps every block for recording
/// to walk back through, however long a test runs or however far it
/// `fast_forward`s.
pub async fn sandbox<T, E>(body: impl AsyncFnOnce(&Sandbox) -> Result<T, E>) -> Result<T, E>
where
    E: From<near_kit::Error>,
{
    let sandbox = Sandbox::start().await;
    if profiling() {
        check_fees(sandbox.near()).await;
    }
    let result = AssertUnwindSafe(body(&sandbox)).catch_unwind().await;
    if let Some(path) = std::env::var_os(OUT_ENV) {
        let recorded = AssertUnwindSafe(record(sandbox.near(), Path::new(&path))).catch_unwind().await;
        // Its panic message is already out; a failed `body` says more.
        if let (Ok(Ok(_)), Err(panic)) = (&result, recorded) {
            std::panic::resume_unwind(panic);
        }
    }
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// A sandbox node, with accounts and contracts at fixed names under its
/// root account.
pub struct Sandbox {
    root: SigningNear,
    node: near_sandbox::Sandbox,
}

impl Sandbox {
    /// Starts a node that keeps its blocks: [`record`] walks the chain back
    /// to genesis, and a node garbage-collects the blocks of all but its
    /// last 5 epochs, which are 60 blocks long in the sandbox. An archival
    /// node moves them to a cold store instead, and its RPC reads both.
    async fn start() -> Self {
        let config = near_sandbox::SandboxConfig {
            additional_config: Some(serde_json::json!({
                "archive": true,
                "save_trie_changes": true,
                "cold_store": { "path": "cold-data" },
                "split_storage": { "enable_split_storage_view_client": true },
            })),
            ..Default::default()
        };
        let node = near_sandbox::Sandbox::start_sandbox_with_config(config)
            .await
            .unwrap_or_else(|e| panic!("near-flow-profile: starting the sandbox: {e}"));
        let key: SecretKey = near_sandbox::config::DEFAULT_GENESIS_ACCOUNT_PRIVATE_KEY
            .parse()
            .expect("near-sandbox's genesis key");
        let root = Near::custom(node.rpc_addr.as_str(), "sandbox")
            .build()
            .with_signer(InMemorySigner::new(near_sandbox::config::DEFAULT_GENESIS_ACCOUNT, key));
        Sandbox { root, node }
    }

    /// The node, for reads and views.
    pub fn near(&self) -> &Near {
        self.root.near()
    }

    /// The root account, which every account here is under.
    pub fn root(&self) -> &SigningNear {
        &self.root
    }

    /// Produces `blocks` blocks at once.
    pub async fn fast_forward(&self, blocks: u64) {
        self.node
            .fast_forward(blocks)
            .await
            .unwrap_or_else(|e| panic!("near-flow-profile: fast-forwarding: {e}"))
    }

    /// An account at `name` under the root account, with 100 NEAR, signing
    /// as itself. Random names put accounts at different places in the
    /// state trie on each run, which changes the gas a receipt spends
    /// reading it: fixed names make profiled gas reproducible.
    pub async fn account(&self, name: &str) -> Result<SigningNear, near_kit::Error> {
        self.create(name, None).await
    }

    /// `contract` built with `cargo near build` (see [`Build`]) and
    /// deployed at `name` (see [`Sandbox::account`]): its account, signing
    /// as itself.
    pub async fn deploy(
        &self,
        name: &str,
        contract: impl Into<Build>,
    ) -> Result<SigningNear, near_kit::Error> {
        let wasm = contract.into().wasm().await;
        self.create(name, Some(wasm)).await
    }

    async fn create(&self, name: &str, wasm: Option<Vec<u8>>) -> Result<SigningNear, near_kit::Error> {
        let id: AccountId = format!("{name}.{}", self.root.account_id())
            .parse()
            .unwrap_or_else(|e| panic!("near-flow-profile: account name `{name}`: {e}"));
        let key = SecretKey::generate_ed25519();
        let mut tx = self
            .root
            .transaction(id.clone())
            .add_action(Action::create_account())
            .add_action(Action::transfer(NearToken::from_near(100)))
            .add_action(Action::add_full_access_key(key.public_key()));
        if let Some(wasm) = wasm {
            tx = tx.add_action(Action::deploy_contract(wasm));
        }
        tx.await?.result()?;
        Ok(self.near().clone().with_signer(InMemorySigner::new(id, key)))
    }
}

/// A contract to build: a package of the test's Cargo workspace, with some
/// of its features. `"name"` converts to the package with its default
/// features.
///
/// It's built with the installed `cargo near build non-reproducible-wasm`
/// (<https://github.com/near/cargo-near#installation>), as for a
/// deployment, and when profiling, with near-flow's `profile` feature too.
/// Its source paths are made independent of the machine, so that its size,
/// which `flow-gas.lock` records, is the same everywhere for one version of
/// cargo-near.
///
/// Each package and set of features builds in its own directory under
/// `target/near-flow-sandbox`, so that switching between contracts doesn't
/// rebuild their dependencies: once built, a contract is up to date in under
/// a second, in any test process and under any test runner. A process asks
/// `cargo near` once per contract.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Build {
    package: String,
    features: BTreeSet<String>,
}

impl Build {
    /// A build of the package `name`, with no features.
    pub fn package(name: &str) -> Self {
        Build { package: name.to_owned(), features: BTreeSet::new() }
    }

    /// Features of the package to build it with.
    pub fn features<S: Into<String>>(mut self, features: impl IntoIterator<Item = S>) -> Self {
        self.features.extend(features.into_iter().map(Into::into));
        self
    }

    /// Its Wasm, as [`Sandbox::deploy`] deploys it: for a contract to
    /// deploy another way, such as in a batch. A process builds each once;
    /// different contracts build in parallel. The build runs off the async
    /// runtime's threads.
    pub async fn wasm(self) -> Vec<u8> {
        static BUILT: LazyLock<Mutex<HashMap<Build, Arc<Built>>>> = LazyLock::new(Default::default);
        let built =
            BUILT.lock().unwrap_or_else(PoisonError::into_inner).entry(self.clone()).or_default().clone();
        tokio::task::spawn_blocking(move || {
            built
                .get_or_init(|| {
                    let wasm = self.cargo_near_build();
                    record_code(&self.package, &wasm);
                    wasm
                })
                .clone()
        })
        .await
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic.into_panic()))
    }

    fn cargo_near_build(&self) -> Vec<u8> {
        let metadata = cargo_metadata::MetadataCommand::new()
            .no_deps()
            .exec()
            .unwrap_or_else(|e| panic!("near-flow-profile: reading the Cargo workspace: {e}"));
        let package =
            metadata.packages.iter().find(|p| p.name.as_str() == self.package).unwrap_or_else(|| {
                panic!("near-flow-profile: no package `{}` in this Cargo workspace", self.package)
            });
        let dir = package.manifest_path.parent().expect("a manifest is in a directory");
        let mut features = self.features.clone();
        // A contract without near-flow has no flows to profile, nor the
        // feature. A feature is named through the dependency's own name.
        let near_flow = package
            .dependencies
            .iter()
            .find(|d| d.name == "near-flow" && d.kind == cargo_metadata::DependencyKind::Normal);
        if let Some(dependency) = near_flow.filter(|_| profiling()) {
            let name = dependency.rename.as_deref().unwrap_or("near-flow");
            features.insert(format!("{name}/{CONTRACT_FEATURE}"));
        }
        let features = Vec::from_iter(features);
        // One target directory per package and features: cargo-near passes
        // each contract its own environment (ABI and build-info paths),
        // which near-sdk's macros track, so contracts sharing one would
        // recompile near-sdk and everything above it on every switch. A
        // feature's `/` becomes `@`, which no feature name has: cargo puts
        // the directory in `LD_LIBRARY_PATH`, where `:` would split it.
        let target_dir = metadata.target_directory.join("near-flow-sandbox").join(&self.package).join(
            if features.is_empty() { "default".to_owned() } else { features.join(",").replace('/', "@") },
        );
        // cargo locks its build, but cargo-near writes the ABI and the
        // optimized Wasm after it: this lock keeps another process (a
        // parallel test runner, or a second run) from reading them half
        // written. It is released when `lock` is dropped.
        std::fs::create_dir_all(&target_dir)
            .unwrap_or_else(|e| panic!("near-flow-profile: creating {target_dir}: {e}"));
        let lock_path = target_dir.join("near-flow-sandbox.lock");
        let lock = std::fs::File::create(&lock_path)
            .unwrap_or_else(|e| panic!("near-flow-profile: creating {lock_path}: {e}"));
        lock.lock().unwrap_or_else(|e| panic!("near-flow-profile: locking {lock_path}: {e}"));
        let opts = cargo_near_build::BuildOpts::builder()
            .manifest_path(package.manifest_path.clone())
            .maybe_features((!features.is_empty()).then(|| features.join(",")))
            .env(vec![(
                cargo_near_build::env_keys::CARGO_ENCODED_RUSTFLAGS.to_owned(),
                rustflags(dir.as_std_path()).join("\x1f"),
            )])
            // Apart from the tests' own, too, so as not to wait on its lock.
            .override_cargo_target_dir(target_dir.to_string())
            .build();
        let path = cargo_near_build::build_with_cli(opts).unwrap_or_else(|e| {
            // The likely cause on a first run, whose compile error is lost
            // in cargo-near's output: flows need their bounds, and only
            // profiling builds without them.
            let hint = if near_flow.is_some() && !profiling() && !dir.join(FILE_NAME).exists() {
                format!(
                    " `{}` has no {FILE_NAME}: run `cargo near-flow profile`, which builds it without one and \
                     writes it.",
                    self.package
                )
            } else {
                String::new()
            };
            panic!("near-flow-profile: building `{}` failed.{hint}\n{e:?}", self.package)
        });
        std::fs::read(&path).unwrap_or_else(|e| panic!("near-flow-profile: {path}: {e}"))
    }
}

/// A build's Wasm, once one caller has built it.
type Built = OnceLock<Vec<u8>>;

impl From<&str> for Build {
    fn from(package: &str) -> Self {
        Build::package(package)
    }
}

/// `cargo near build`'s flags, `-C link-arg=-s` (it adds `--cfg near`; setting
/// the variable replaces them, see cargo-near-build's `env_keys`), and
/// stable source paths. Panic locations embed the paths of dependencies and
/// the standard library, so the Wasm's size would otherwise depend on where
/// the Cargo home and the toolchain live. The standard library's source is
/// at `/rustc/<commit hash>` in the toolchain, or in the sysroot when
/// `rust-src` is installed: both end up as the former. `rustc` runs in the
/// package's directory, so that it is the toolchain the build uses.
fn rustflags(dir: &Path) -> Vec<String> {
    let rustc = |arg: &str| {
        let out = Command::new("rustc").current_dir(dir).arg(arg).output().expect("running rustc");
        assert!(out.status.success(), "rustc {arg} failed");
        String::from_utf8(out.stdout).expect("rustc's output is UTF-8")
    };
    let sysroot = rustc("--print=sysroot");
    let version = rustc("-vV");
    let commit = version.lines().find_map(|l| l.strip_prefix("commit-hash: ")).expect("rustc's commit hash");
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".cargo")))
        .expect("CARGO_HOME or HOME");
    let remap = |from: &Path, to: &str| format!("--remap-path-prefix={}={to}", from.display());
    vec![
        "-C".to_owned(),
        "link-arg=-s".to_owned(),
        remap(&cargo_home, "/cargo"),
        remap(&Path::new(sysroot.trim()).join("lib/rustlib/src/rust"), &format!("/rustc/{commit}")),
    ]
}

/// Records the size of a contract's Wasm as it is deployed. Does nothing
/// when not profiling.
fn record_code(package: &str, wasm: &[u8]) {
    let Some(path) = std::env::var_os(OUT_ENV) else { return };
    let o = Observation {
        package: package.to_owned(),
        flow: String::new(),
        step: 0,
        measured: Measured::Code,
        gas: wasm.len() as u64,
        layout: None,
        setting: None,
        exact: false,
        prebuilt: false,
        settings_unknown: false,
        depth: 0,
        nested: 0,
        level: 0,
    };
    append(Path::new(&path), &[o]).expect("near-flow-profile: writing observations");
}

/// Appends the observations of every transaction the node ran, in order.
async fn record(near: &Near, path: &Path) {
    for (hash, signer) in transactions(near).await {
        let receipts = receipts(near, hash, &signer).await;
        append(path, &observe(&receipts)).expect("near-flow-profile: writing observations");
    }
}

/// A chunk's transactions, as the `chunk` RPC method gives them.
#[derive(Deserialize)]
struct Chunk {
    transactions: Vec<ChunkTransaction>,
}

#[derive(Deserialize)]
struct ChunkTransaction {
    hash: CryptoHash,
    signer_id: AccountId,
}

/// Every transaction on the node's chain, oldest first: from its head back
/// to genesis, the transactions of each block's new chunks. A chunk with no
/// transactions has the empty Merkle root, and isn't asked for.
async fn transactions(near: &Near) -> Vec<(CryptoHash, AccountId)> {
    let block = async |reference: BlockReference| {
        near.rpc()
            .block(reference)
            .await
            .unwrap_or_else(|e| panic!("near-flow-profile: reading a block: {e}"))
    };
    let mut transactions = Vec::new();
    let mut head = block(Finality::Optimistic.into()).await;
    loop {
        for chunk in head.chunks.iter().rev() {
            if chunk.height_included != head.header.height || chunk.tx_root == CryptoHash::ZERO {
                continue;
            }
            let chunk: Chunk = near
                .rpc()
                .request("chunk", serde_json::json!({ "chunk_id": chunk.chunk_hash.to_string() }))
                .await
                .unwrap_or_else(|e| panic!("near-flow-profile: reading a chunk: {e}"));
            transactions.extend(chunk.transactions.into_iter().rev().map(|t| (t.hash, t.signer_id)));
        }
        if head.header.prev_hash == CryptoHash::ZERO {
            break;
        }
        head = block(BlockReference::from(head.header.prev_hash)).await;
    }
    transactions.reverse();
    transactions
}

/// One transaction's receipts, with their gas profiles: none for one a
/// chunk included that turned out invalid, which never ran.
async fn receipts(near: &Near, tx_hash: CryptoHash, sender: &AccountId) -> Vec<Receipt> {
    let response = match near.rpc().tx_status(&tx_hash, sender, TxExecutionStatus::Final).await {
        Ok(response) => response,
        Err(near_kit::rpc::RpcError::TransactionNotFound { .. }) => {
            eprintln!(
                "near-flow-profile: skipping transaction {tx_hash}: the node has no outcome for it, as for one \
                 that was included but invalid"
            );
            return Vec::new();
        }
        Err(e) => panic!("near-flow-profile: reading a transaction's receipts: {e}"),
    };
    let tx = response.outcome.expect("a final transaction has an outcome");
    let refunds: HashSet<_> =
        tx.receipts.iter().filter(|r| r.predecessor_id == "system").map(|r| r.receipt_id).collect();
    tx.receipts_outcome
        .into_iter()
        .map(|o| {
            let costs = o.outcome.metadata.and_then(|m| m.gas_profile).unwrap_or_default();
            // Every action cost a receipt pays is for receipts it creates,
            // but the data it returns to the receipts waiting for it.
            let creating = costs
                .iter()
                .filter(|c| c.cost_category == "ACTION_COST" && c.cost != "NEW_DATA_RECEIPT_BYTE")
                .map(|c| c.gas_used.as_gas())
                .sum();
            Receipt {
                refund: refunds.contains(&o.id),
                id: o.id.to_string(),
                logs: o.outcome.logs,
                children: o.outcome.receipt_ids.iter().map(ToString::to_string).collect(),
                gas_burnt: o.outcome.gas_burnt.as_gas(),
                spent: costs.iter().map(|c| c.gas_used.as_gas()).sum(),
                creating,
            }
        })
        .collect()
}

/// Fails unless the node charges [`costs::fees`] for the receipts
/// near-flow creates and the host functions it prices.
async fn check_fees(near: &Near) {
    use crate::costs::fees::*;
    let config: serde_json::Value = near
        .rpc()
        .request("EXPERIMENTAL_protocol_config", serde_json::json!({ "finality": "final" }))
        .await
        .unwrap_or_else(|e| panic!("near-flow-profile: reading the protocol config: {e}"));
    let mismatch = |what: &str| {
        format!(
            "near-flow-profile: the sandbox (protocol version {}) has another {what} than near-flow knows \
             (protocol version 88): update `near_flow_gas::costs::fees`",
            config["protocol_version"]
        )
    };
    let at = |pointer: &str| {
        config
            .pointer(&format!("/runtime_config{pointer}"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_else(|| panic!("near-flow-profile: the protocol config has no {pointer}"))
    };
    let fee = |f: &str| {
        let f = format!("/transaction_costs/{f}");
        ["send_sir", "send_not_sir", "execution"].map(|k| at(&format!("{f}/{k}")))
    };
    for (what, charged, known) in [
        ("action receipt fee", fee("action_receipt_creation_config"), [ACTION_RECEIPT; 3]),
        ("data receipt fee", fee("data_receipt_creation_config/base_cost"), [DATA_RECEIPT; 3]),
        (
            "data receipt byte fee",
            fee("data_receipt_creation_config/cost_per_byte"),
            [DATA_RECEIPT_BYTE_EXEC, DATA_RECEIPT_BYTE_SEND, DATA_RECEIPT_BYTE_EXEC],
        ),
        (
            "function call fee",
            fee("action_creation_config/function_call_cost"),
            [FUNCTION_CALL_SEND, FUNCTION_CALL_SEND, FUNCTION_CALL_EXEC],
        ),
        (
            "function call byte fee",
            fee("action_creation_config/function_call_cost_per_byte"),
            [FUNCTION_CALL_BYTE_SEND_SIR, FUNCTION_CALL_BYTE_SEND, FUNCTION_CALL_BYTE_EXEC],
        ),
    ] {
        assert_eq!(charged, known, "{}", mismatch(what));
    }
    for (cost, known) in [
        ("storage_read_base", STORAGE_READ_BASE),
        ("storage_read_key_byte", STORAGE_READ_KEY_BYTE),
        ("storage_read_value_byte", STORAGE_READ_VALUE_BYTE),
        ("storage_write_value_byte", STORAGE_WRITE_VALUE_BYTE),
        ("storage_write_evicted_byte", STORAGE_WRITE_EVICTED_BYTE),
        ("read_register_byte", READ_REGISTER_BYTE),
        ("write_register_byte", WRITE_REGISTER_BYTE),
        ("read_memory_byte", READ_MEMORY_BYTE),
        ("write_memory_byte", WRITE_MEMORY_BYTE),
        ("log_byte", LOG_BYTE),
        ("utf8_decoding_byte", UTF8_DECODING_BYTE),
        ("contract_loading_base", CONTRACT_LOADING_BASE),
        ("contract_loading_bytes", CONTRACT_LOADING_BYTE),
    ] {
        assert_eq!(
            at(&format!("/wasm_config/ext_costs/{cost}")),
            known,
            "{}",
            mismatch(&format!("`{cost}`"))
        );
    }
    assert_eq!(
        at("/wasm_config/limit_config/max_contract_size"),
        MAX_CONTRACT_SIZE,
        "{}",
        mismatch("`max_contract_size`")
    );
}
