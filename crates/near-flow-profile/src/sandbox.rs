//! The sandbox runner: [`sandbox`] runs a test on a fresh sandbox node,
//! where [`Sandbox::deploy`] builds contracts with `cargo near build` and
//! deploys them at fixed names. Under `cargo near-flow profile`, it records
//! every receipt the node ran.

use std::collections::{BTreeSet, HashMap};
use std::ops::Deref;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};

use futures_util::FutureExt;
use near_jsonrpc_client::{methods, JsonRpcClient};
use near_jsonrpc_primitives::types::chunks::ChunkReference;
use near_jsonrpc_primitives::types::transactions::{RpcTransactionError, TransactionInfo};
use near_primitives::hash::CryptoHash;
use near_primitives::types::{AccountId, BlockId, BlockReference, Finality};
use near_primitives::views::{FinalExecutionOutcomeViewEnum, TxExecutionStatus};
use near_workspaces::error::SandboxErrorCode;
use near_workspaces::network::{self, ValidatorKey};
use near_workspaces::types::NearToken;
use near_workspaces::{Account, Contract, Worker};

use crate::{append, observe, profiling, Measured, Observation, Receipt, CONTRACT_FEATURE, OUT_ENV};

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
    E: From<near_workspaces::error::Error>,
{
    let sandbox = Sandbox::start().await?;
    if profiling() {
        check_fees(&sandbox).await;
    }
    let result = AssertUnwindSafe(body(&sandbox)).catch_unwind().await;
    if let Some(path) = std::env::var_os(OUT_ENV) {
        let recorded = AssertUnwindSafe(record(&sandbox, Path::new(&path))).catch_unwind().await;
        // Its panic message is already out; a failed `body` says more.
        if let (Ok(Ok(_)), Err(panic)) = (&result, recorded) {
            std::panic::resume_unwind(panic);
        }
    }
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// A sandbox node, as near-workspaces runs it (this derefs to its
/// [`Worker`]), with accounts and contracts at fixed names.
pub struct Sandbox {
    worker: Worker<network::Sandbox>,
    // The node, stopped when this is dropped.
    _node: near_sandbox::Sandbox,
}

impl Deref for Sandbox {
    type Target = Worker<network::Sandbox>;

    fn deref(&self) -> &Worker<network::Sandbox> {
        &self.worker
    }
}

impl Sandbox {
    /// Starts a node as `near_workspaces::sandbox()` does (near-workspaces
    /// 0.24's `SandboxServer::run_new_with_version`), but one that
    /// keeps its blocks: [`record`] walks the chain back to genesis, and a
    /// node garbage-collects the blocks of all but its last 5 epochs, which
    /// are 60 blocks long in the sandbox. An archival node moves them to a
    /// cold store instead, and its RPC reads both.
    async fn start() -> near_workspaces::Result<Self> {
        let config = near_sandbox::SandboxConfig {
            additional_accounts: vec![near_sandbox::GenesisAccount::default_with_name(
                "registrar".parse().expect("a valid account id"),
            )],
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
            .map_err(|e| near_workspaces::error::Error::custom(SandboxErrorCode::RunFailure.into(), e))?;
        let worker = near_workspaces::sandbox()
            .rpc_addr(&node.rpc_addr)
            .validator_key(ValidatorKey::HomeDir(node.home_dir.path().to_owned()))
            .await?;
        Ok(Sandbox { worker, _node: node })
    }

    /// An account at `name` under the root account, with 100 NEAR. Random
    /// names (`dev_deploy`) put accounts at different places in the state
    /// trie on each run, which changes the gas a receipt spends reading it:
    /// fixed names make profiled gas reproducible.
    pub async fn account(&self, name: &str) -> near_workspaces::Result<Account> {
        Ok(self
            .root_account()?
            .create_subaccount(name)
            .initial_balance(NearToken::from_near(100))
            .transact()
            .await?
            .into_result()?)
    }

    /// `contract` built with `cargo near build` (see [`Build`]) and
    /// deployed at `name` (see [`Sandbox::account`]).
    pub async fn deploy(&self, name: &str, contract: impl Into<Build>) -> near_workspaces::Result<Contract> {
        let wasm = contract.into().wasm().await;
        Ok(self.account(name).await?.deploy(&wasm).await?.into_result()?)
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
        let path = cargo_near_build::build_with_cli(opts)
            .unwrap_or_else(|e| panic!("near-flow-profile: building `{}`: {e:?}", self.package));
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

/// Records the size of a contract's Wasm as it is deployed, and the
/// cargo-near that built it. Does nothing when not profiling.
fn record_code(package: &str, wasm: &[u8]) {
    let Some(path) = std::env::var_os(OUT_ENV) else { return };
    let o = Observation {
        cargo_near_version: Some(cargo_near_version().to_owned()),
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
    };
    append(Path::new(&path), &[o]).expect("near-flow-profile: writing observations");
}

/// The installed cargo-near's version, as `cargo near --version` gives it
/// (`cargo-near-near 0.24.0`): the `cargo near` that
/// [`cargo_near_build::build_with_cli`] runs. Asked once per process.
fn cargo_near_version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| {
        let out = Command::new("cargo")
            .args(["near", "--version"])
            .output()
            .unwrap_or_else(|e| panic!("near-flow-profile: running `cargo near --version`: {e}"));
        assert!(
            out.status.success(),
            "near-flow-profile: `cargo near --version` failed (is cargo-near installed?): {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        let version = text.split_whitespace().nth(1);
        version
            .unwrap_or_else(|| panic!("near-flow-profile: `cargo near --version` printed {text:?}"))
            .to_owned()
    })
}

/// Appends the observations of every transaction the node ran, in order.
async fn record(sandbox: &Sandbox, path: &Path) {
    let client = JsonRpcClient::connect(sandbox.rpc_addr());
    for (hash, signer) in transactions(&client).await {
        let receipts = receipts(&client, hash, signer).await;
        append(path, &observe(&receipts)).expect("near-flow-profile: writing observations");
    }
}

/// How many times a request to the node is made: 200 ms apart at first,
/// doubling, so it waits about 3 s in all. A sandbox node under load
/// (several in parallel, one per test) can turn a query down ("unable to
/// fulfill the query request").
const RPC_ATTEMPTS: u32 = 5;

async fn retry<T, E: std::fmt::Display>(what: &str, mut request: impl AsyncFnMut() -> Result<T, E>) -> T {
    let mut attempt = 0;
    loop {
        match request().await {
            Ok(response) => return response,
            Err(e) if attempt + 1 == RPC_ATTEMPTS => {
                panic!("near-flow-profile: {what} ({RPC_ATTEMPTS} attempts): {e}")
            }
            Err(_) => {
                tokio::time::sleep(std::time::Duration::from_millis((1 << attempt) * 200)).await;
                attempt += 1;
            }
        }
    }
}

/// Every transaction on the node's chain, oldest first: from its head back
/// to genesis, the transactions of each block's new chunks. A chunk with no
/// transactions has the empty Merkle root, and isn't asked for.
async fn transactions(client: &JsonRpcClient) -> Vec<(CryptoHash, AccountId)> {
    let block = async |block_reference: BlockReference| {
        retry("reading a block", async || {
            client.call(methods::block::RpcBlockRequest { block_reference: block_reference.clone() }).await
        })
        .await
    };
    let mut transactions = Vec::new();
    let mut head = block(BlockReference::Finality(Finality::None)).await;
    loop {
        for chunk in head.chunks.iter().rev() {
            if chunk.height_included != head.header.height || chunk.tx_root == CryptoHash::default() {
                continue;
            }
            let chunk_id = chunk.chunk_hash;
            let chunk = retry("reading a chunk", async || {
                client
                    .call(methods::chunk::RpcChunkRequest {
                        chunk_reference: ChunkReference::ChunkHash { chunk_id },
                    })
                    .await
            })
            .await;
            transactions.extend(chunk.transactions.into_iter().rev().map(|t| (t.hash, t.signer_id)));
        }
        if head.header.prev_hash == CryptoHash::default() {
            break;
        }
        head = block(BlockReference::BlockId(BlockId::Hash(head.header.prev_hash))).await;
    }
    transactions.reverse();
    transactions
}

/// One transaction's receipts, with their gas profiles: none for one a
/// chunk included that turned out invalid, which never ran.
async fn receipts(client: &JsonRpcClient, tx_hash: CryptoHash, sender_account_id: AccountId) -> Vec<Receipt> {
    let transaction_info = TransactionInfo::TransactionId { tx_hash, sender_account_id };
    let outcome = retry("reading a transaction's receipts", async || {
        // As near-workspaces asks, for nodes before `tx_status` had receipts.
        #[allow(deprecated)]
        let request = methods::EXPERIMENTAL_tx_status::RpcTransactionStatusRequest {
            transaction_info: transaction_info.clone(),
            wait_until: TxExecutionStatus::Final,
        };
        match client.call(request).await {
            Ok(response) => Ok(response.final_execution_outcome),
            Err(e) if matches!(e.handler_error(), Some(RpcTransactionError::UnknownTransaction { .. })) => {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    })
    .await;
    let tx = match outcome {
        None => {
            eprintln!(
                "near-flow-profile: skipping transaction {tx_hash}: the node has no outcome for it, as for one \
                 that was included but invalid"
            );
            return Vec::new();
        }
        Some(FinalExecutionOutcomeViewEnum::FinalExecutionOutcomeWithReceipt(tx)) => tx,
        Some(_) => panic!("near-flow-profile: the node returned no receipts for a transaction"),
    };
    let refunds: std::collections::HashSet<_> =
        tx.receipts.iter().filter(|r| r.predecessor_id == "system").map(|r| r.receipt_id).collect();
    tx.final_outcome
        .receipts_outcome
        .into_iter()
        .map(|o| {
            let costs = o.outcome.metadata.gas_profile.unwrap_or_default();
            let gas = |c: &near_primitives::views::CostGasUsed| c.gas_used.as_gas();
            // Every action cost a receipt pays is for receipts it creates,
            // but the data it returns to the receipts waiting for it.
            let creating = costs
                .iter()
                .filter(|c| c.cost_category == "ACTION_COST" && c.cost != "NEW_DATA_RECEIPT_BYTE")
                .map(gas)
                .sum();
            Receipt {
                refund: refunds.contains(&o.id),
                id: o.id.to_string(),
                logs: o.outcome.logs,
                children: o.outcome.receipt_ids.iter().map(ToString::to_string).collect(),
                gas_burnt: o.outcome.gas_burnt.as_gas(),
                spent: costs.iter().map(gas).sum(),
                creating,
            }
        })
        .collect()
}

/// Fails unless the node charges [`costs::fees`] for the receipts
/// near-flow creates and the host functions it prices.
async fn check_fees(worker: &Worker<network::Sandbox>) {
    use crate::costs::fees::*;
    let config = worker
        .protocol_config(BlockReference::Finality(Finality::Final))
        .await
        .unwrap_or_else(|e| panic!("near-flow-profile: reading the protocol config: {e}"));
    let mismatch = |what: &str| {
        format!(
            "near-flow-profile: the sandbox (protocol version {}) has another {what} than near-flow knows \
             (protocol version 88): update `near_flow_gas::costs::fees`",
            config.protocol_version
        )
    };
    let costs = &config.runtime_config.transaction_costs;
    macro_rules! fee {
        ($f:expr) => {
            [$f.send_sir, $f.send_not_sir, $f.execution].map(|g| g.as_gas())
        };
    }
    for (what, charged, known) in [
        ("action receipt fee", fee!(costs.action_receipt_creation_config), [ACTION_RECEIPT; 3]),
        ("data receipt fee", fee!(costs.data_receipt_creation_config.base_cost), [DATA_RECEIPT; 3]),
        (
            "data receipt byte fee",
            fee!(costs.data_receipt_creation_config.cost_per_byte),
            [DATA_RECEIPT_BYTE_EXEC, DATA_RECEIPT_BYTE_SEND, DATA_RECEIPT_BYTE_EXEC],
        ),
        (
            "function call fee",
            fee!(costs.action_creation_config.function_call_cost),
            [FUNCTION_CALL_SEND, FUNCTION_CALL_SEND, FUNCTION_CALL_EXEC],
        ),
        (
            "function call byte fee",
            fee!(costs.action_creation_config.function_call_cost_per_byte),
            [FUNCTION_CALL_BYTE_SEND_SIR, FUNCTION_CALL_BYTE_SEND, FUNCTION_CALL_BYTE_EXEC],
        ),
    ] {
        assert_eq!(charged, known, "{}", mismatch(what));
    }
    let ext = &config.runtime_config.wasm_config.ext_costs;
    for (what, charged, known) in [
        ("`storage_read_base`", ext.storage_read_base, STORAGE_READ_BASE),
        ("`storage_read_key_byte`", ext.storage_read_key_byte, STORAGE_READ_KEY_BYTE),
        ("`storage_read_value_byte`", ext.storage_read_value_byte, STORAGE_READ_VALUE_BYTE),
        ("`storage_write_value_byte`", ext.storage_write_value_byte, STORAGE_WRITE_VALUE_BYTE),
        ("`storage_write_evicted_byte`", ext.storage_write_evicted_byte, STORAGE_WRITE_EVICTED_BYTE),
        ("`read_register_byte`", ext.read_register_byte, READ_REGISTER_BYTE),
        ("`write_register_byte`", ext.write_register_byte, WRITE_REGISTER_BYTE),
        ("`read_memory_byte`", ext.read_memory_byte, READ_MEMORY_BYTE),
        ("`write_memory_byte`", ext.write_memory_byte, WRITE_MEMORY_BYTE),
        ("`log_byte`", ext.log_byte, LOG_BYTE),
        ("`utf8_decoding_byte`", ext.utf8_decoding_byte, UTF8_DECODING_BYTE),
        ("`contract_loading_base`", ext.contract_loading_base, CONTRACT_LOADING_BASE),
        ("`contract_loading_bytes`", ext.contract_loading_bytes, CONTRACT_LOADING_BYTE),
    ] {
        assert_eq!(charged.as_gas(), known, "{}", mismatch(what));
    }
    let limits = &config.runtime_config.wasm_config.limit_config;
    assert_eq!(limits.max_contract_size, MAX_CONTRACT_SIZE, "{}", mismatch("`max_contract_size`"));
}
