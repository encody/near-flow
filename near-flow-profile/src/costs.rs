// near-flow's cost model, the one table the planner, the runtime, the
// profiler's fee check and the calibration test all read: `near-flow`
// embeds this file through `near_flow_macros::costs!()`. Keep it free of
// dependencies and of paths outside it.

/// `gas` in Tgas, to the nearest tenth, for messages.
pub fn tgas(gas: u64) -> String {
    let tenths = (gas + fees::TGAS / 20) / (fees::TGAS / 10);
    format!("{}.{} Tgas", tenths / 10, tenths % 10)
}

/// The protocol's fees and host costs near-flow pays, as of protocol version
/// 88. `cargo near-flow profile` fails when the sandbox charges others.
pub mod fees {
    pub const TGAS: u64 = 1_000_000_000_000;
    /// The protocol's `max_total_prepaid_gas` (1 Pgas since protocol
    /// version 83).
    pub const MAX_PREPAID_GAS: u64 = 1000 * TGAS;
    /// An action receipt: sending it (either way) and its execution, each.
    pub const ACTION_RECEIPT: u64 = 108_059_500_000;
    /// A function call: sending it (either way) and its execution.
    pub const FUNCTION_CALL_SEND: u64 = 200_000_000_000;
    pub const FUNCTION_CALL_EXEC: u64 = 780_000_000_000;
    /// Per byte of a function call's method name and arguments: sending it to
    /// the creator's own account, to another, and its execution.
    pub const FUNCTION_CALL_BYTE_SEND_SIR: u64 = 2_235_934;
    pub const FUNCTION_CALL_BYTE_SEND: u64 = 47_683_715;
    pub const FUNCTION_CALL_BYTE_EXEC: u64 = 2_235_934;
    /// A data dependency (`.then`): sending its data receipt and its
    /// execution, each.
    pub const DATA_RECEIPT: u64 = 36_486_732_312;
    /// Per byte of a result returned to a receipt on another account: its
    /// data receipt's send and execution fees, which the callee pays.
    pub const DATA_RECEIPT_BYTE_SEND: u64 = 47_683_715;
    pub const DATA_RECEIPT_BYTE_EXEC: u64 = 17_212_011;
    pub const DATA_RECEIPT_BYTE: u64 = DATA_RECEIPT_BYTE_SEND + DATA_RECEIPT_BYTE_EXEC;

    /// Host costs around the contract's state.
    pub const STORAGE_READ_BASE: u64 = 56_356_845_749;
    pub const STORAGE_READ_KEY_BYTE: u64 = 30_952_533;
    pub const STORAGE_READ_VALUE_BYTE: u64 = 5_611_004;
    pub const STORAGE_WRITE_VALUE_BYTE: u64 = 31_018_539;
    pub const STORAGE_WRITE_EVICTED_BYTE: u64 = 32_117_307;
    pub const READ_REGISTER_BYTE: u64 = 98_562;
    pub const WRITE_REGISTER_BYTE: u64 = 3_801_564;
    pub const READ_MEMORY_BYTE: u64 = 3_801_333;
    pub const WRITE_MEMORY_BYTE: u64 = 2_723_772;
    /// Logging a byte, or panicking with it: its UTF-8 check and the log.
    pub const LOG_BYTE: u64 = 13_198_791;
    pub const UTF8_DECODING_BYTE: u64 = 291_580_479;
    /// Loading the contract's Wasm, which every receipt that runs its code
    /// pays: a base and per byte of the code.
    pub const CONTRACT_LOADING_BASE: u64 = 35_445_963;
    pub const CONTRACT_LOADING_BYTE: u64 = 1_089_295;
    /// The protocol's `max_contract_size`, 4 MiB.
    pub const MAX_CONTRACT_SIZE: u64 = 4 * 1024 * 1024;

    /// Creating a function-call receipt with `bytes` of method name and
    /// arguments, on the creator's own account or another's.
    pub const fn receipt(own: bool, bytes: u64) -> u64 {
        let send = if own { FUNCTION_CALL_BYTE_SEND_SIR } else { FUNCTION_CALL_BYTE_SEND };
        2 * ACTION_RECEIPT
            + FUNCTION_CALL_SEND
            + FUNCTION_CALL_EXEC
            + bytes * (send + FUNCTION_CALL_BYTE_EXEC)
    }

    /// Making a receipt wait for another's result.
    pub const DEPENDENCY: u64 = 2 * DATA_RECEIPT;
    /// An external method name, at NEAR's longest.
    pub const METHOD_BYTES: u64 = 256;
    /// Reading `STATE`'s key and base cost.
    pub const STATE_READ: u64 = STORAGE_READ_BASE + 5 * STORAGE_READ_KEY_BYTE;
    /// Returning a value (`value_return`, `promise_return`) itself, rounded
    /// up, for reports only.
    pub const RETURN: u64 = 60_000_000_000;
}

/// Gas per byte of what the budget charges by size (ADR 0002, C): each size
/// at its type's bound (`MaxBorshSize`, `MaxJsonLen`), or at its cap when the
/// type has none, times one of these prices.
///
/// Encoding and decoding are calibrated, not fitted per contract: each is the
/// costliest shape per byte that near-flow's sandbox tests measure on its
/// probe contract (`decoding_ceilings_cover_costly_shapes`, which fails if
/// one goes over), plus [`prices::CALIBRATION_MARGIN`] percent, since the same
/// shape costs differently in another build of the same code. Fees and host
/// costs are [`fees`]'. **This is where the budget can under-count**: a shape
/// costlier per byte than those measured (a `Serialize` or
/// `BorshDeserialize` written by hand, deeper nesting), or a build more than
/// the margin slower than the probe's (other settings or serde/borsh
/// versions than near-flow's examples, `opt-level = "z"` with LTO). So can
/// the contract's state outgrowing its headroom
/// (`#[flow(state_headroom = ..)]`) while a flow is in flight.
pub mod prices {
    use super::fees::*;

    /// Added to each measured codec ceiling, in percent.
    pub const CALIBRATION_MARGIN: u64 = 20;

    const fn calibrated(measured: u64) -> u64 {
        measured + measured * CALIBRATION_MARGIN / 100
    }

    /// Decoding JSON, including reading it: a map of short string keys
    /// (`{"0":1,..}`) measured 620 Mgas a byte, `[[],[],..]` 338, `[1,1,..]`
    /// 304.
    pub const JSON_DECODE_BYTE: u64 = calibrated(620_000_000);
    /// Decoding Borsh, including reading it: a `BTreeSet<u16>` measured 333
    /// Mgas a byte, a `Vec` of unit enums 262, `Vec<bool>` 226.
    pub const BORSH_DECODE_BYTE: u64 = calibrated(333_000_000);
    /// Encoding JSON: a `Vec<Option<u8>>` of `Some`s (`[1,1,..]`) measured 272
    /// Mgas a byte, a `Vec<u8>` 268.
    pub const JSON_ENCODE_BYTE: u64 = calibrated(272_000_000);
    /// Encoding Borsh: a `Vec` of unit enums measured 183 Mgas a byte, a
    /// `BTreeSet<u16>` 162. Every shape measured encodes for less than it
    /// decodes.
    pub const BORSH_ENCODE_BYTE: u64 = calibrated(183_000_000);
    /// Copying a byte of a continuation's local into or out of its blob, and
    /// a string byte of a continuation (its trace id, labels and notes)
    /// encoded or decoded: measured 1.6 and 11 Mgas.
    pub const BLOB_BYTE: u64 = calibrated(1_600_000);
    pub const TEXT_BYTE: u64 = calibrated(11_000_000);

    /// Sending a byte of a function call's arguments: reading it from memory,
    /// its send fee (to the contract itself, or another account) and the
    /// execution fee the sender prepays.
    pub const SEND_BYTE: u64 = READ_MEMORY_BYTE + FUNCTION_CALL_BYTE_SEND_SIR + FUNCTION_CALL_BYTE_EXEC;
    pub const CALL_SEND_BYTE: u64 = READ_MEMORY_BYTE + FUNCTION_CALL_BYTE_SEND + FUNCTION_CALL_BYTE_EXEC;
    /// A byte of a result returned to the flow: the callee's data receipt
    /// fees.
    pub const RESULT_SEND_BYTE: u64 = DATA_RECEIPT_BYTE;

    /// A call argument byte: encoded once and sent to another account.
    pub const JSON_ARG_BYTE: u64 = JSON_ENCODE_BYTE + CALL_SEND_BYTE;
    pub const BORSH_ARG_BYTE: u64 = BORSH_ENCODE_BYTE + CALL_SEND_BYTE;
    /// A byte of a local carried across an `.await`: encoded into its blob and
    /// sent by the step awaiting; copied out and decoded by the resume.
    pub const CARRIED_SEND_BYTE: u64 = BORSH_ENCODE_BYTE + BLOB_BYTE + SEND_BYTE;
    pub const CARRIED_RECV_BYTE: u64 = BLOB_BYTE + BORSH_DECODE_BYTE;
    /// A byte of a continuation's text, sent and received.
    pub const TEXT_SEND_BYTE: u64 = TEXT_BYTE + SEND_BYTE;
    pub const TEXT_RECV_BYTE: u64 = TEXT_BYTE;
    /// Host costs per byte of reading the contract's `STATE` (storage into a
    /// register, into memory) and writing it (from memory, plus the value it
    /// replaces into a register).
    pub const STATE_READ_BYTE: u64 =
        STORAGE_READ_VALUE_BYTE + WRITE_REGISTER_BYTE + READ_REGISTER_BYTE + WRITE_MEMORY_BYTE;
    pub const STATE_WRITE_BYTE: u64 =
        READ_MEMORY_BYTE + STORAGE_WRITE_VALUE_BYTE + STORAGE_WRITE_EVICTED_BYTE + WRITE_REGISTER_BYTE;
    /// Reading only `STATE`'s length: the value into a register.
    pub const STATE_LEN_BYTE: u64 = STORAGE_READ_VALUE_BYTE + WRITE_REGISTER_BYTE;
    /// A byte of the contract's `STATE`, which a receipt reads, decodes,
    /// encodes and writes back.
    pub const STATE_BYTE: u64 = STATE_READ_BYTE + BORSH_DECODE_BYTE + BORSH_ENCODE_BYTE + STATE_WRITE_BYTE;
    /// A byte of a line near-flow's own receipts are sent (a note, a reject
    /// message, a trace prefix): read from the input, copied, and logged.
    pub const LINE_BYTE: u64 = WRITE_REGISTER_BYTE
        + READ_REGISTER_BYTE
        + WRITE_MEMORY_BYTE
        + TEXT_BYTE
        + READ_MEMORY_BYTE
        + LOG_BYTE
        + UTF8_DECODING_BYTE;
    /// A byte of the flow's outcome: encoded and returned by the step that
    /// ends the flow; read, copied out and in, and returned by each receipt
    /// passing it on.
    pub const OUTCOME_SEND_BYTE: u64 = JSON_ENCODE_BYTE + READ_MEMORY_BYTE + DATA_RECEIPT_BYTE;
    pub const OUTCOME_PASS_BYTE: u64 = WRITE_REGISTER_BYTE
        + READ_REGISTER_BYTE
        + WRITE_MEMORY_BYTE
        + 2 * BLOB_BYTE
        + READ_MEMORY_BYTE
        + DATA_RECEIPT_BYTE;
}

/// The largest messages near-flow sends between its own receipts, for their
/// fees. near-flow's format test checks each against its largest encoding.
pub mod messages {
    /// A trace id: a 32-byte seed in base58.
    pub const TRACE_ID_LEN: usize = 44;
    /// The longest trace line, note line or reject message.
    pub const MAX_LINE: usize = 512;
    /// `FinalizeArgs`: `flow`, `step`, `outermost` and a trace id.
    pub const FINALIZE_ARGS_LEN: usize = 8 + 2 + 1 + 4 + TRACE_ID_LEN;
    /// `WrapArgs`: an exit, a length cap and a trace line.
    pub const WRAP_ARGS_LEN: usize = 2 + 4 + 4 + MAX_LINE;
}

/// Static gas for receipts no `flow-gas.lock` bounds (unprofiled flows); and
/// the default size caps.
pub mod defaults {
    use super::fees::TGAS;

    /// The entry receipt (step 0).
    pub const ENTRY: u64 = 10 * TGAS;
    /// One resume step's own work.
    pub const RESUME: u64 = 10 * TGAS;
    /// A finalizer: reading the step's outcome and releasing locks.
    pub const FINALIZE: u64 = 8 * TGAS;
    /// near-flow's own code in `__flow_wrap`, `__flow_reject` and
    /// `__flow_note`, which never read the contract's state: about 0.1 Tgas
    /// each on near-flow's probe, without loading the contract.
    pub const SHARED_CODE: u64 = TGAS / 4;

    /// `__flow_wrap`, `__flow_reject` or `__flow_note` in a contract whose
    /// Wasm is `code_size` bytes (the largest the protocol allows, if
    /// unknown), for a contract whose tests never create it: its code and
    /// loading the contract, but the lines it logs, which are priced by size.
    pub const fn shared(code_size: Option<u64>) -> u64 {
        let size = match code_size {
            Some(size) => size,
            None => super::fees::MAX_CONTRACT_SIZE,
        };
        SHARED_CODE + super::fees::CONTRACT_LOADING_BASE + size * super::fees::CONTRACT_LOADING_BYTE
    }

    /// The size caps' defaults, in bytes: a call's result and arguments, and
    /// a continuation.
    pub const MAX_RESULT_LEN: usize = 16 * 1024;
    pub const MAX_ARGS_LEN: usize = 64 * 1024;
    pub const MAX_CONTINUATION_LEN: usize = 16 * 1024;
}
