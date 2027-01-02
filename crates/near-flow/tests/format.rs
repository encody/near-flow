//! Guards `FORMAT_VERSION`: changing how near-flow encodes a message fails
//! here until the version in `near-flow-macros` is bumped and these fixtures
//! are recorded again. The drain's storage records count too: new code reads
//! the records old code wrote when `drain::assert_drained()` checks an
//! upgrade.

use std::marker::PhantomData;

use near_flow::__private::bound::{self, Caps, Carried, LABEL_LEN, Labels, MAX_LINE, TRACE_ID_LEN};
use near_flow::__private::{Continuation, FinalizeArgs, FlowOutcome, WrapArgs, borsh};
use near_flow::config::costs::messages::{FINALIZE_ARGS_LEN, WRAP_ARGS_LEN};
use near_flow::drain::{Entry, InFlight};
use near_flow::{BoundedString, BoundedVec, Call, MaxBorshSize};

const RECORDED_FOR: u32 = 5;

fn fixtures() -> Vec<(&'static str, Vec<u8>)> {
    let cont = Continuation {
        flow: 7,
        step: 2,
        schema: [1, 2, 3, 4, 5, 6, 7, 8],
        reserve: 9,
        vars: vec![vec![10], vec![]],
        caps: vec![11, 12],
        trace: "t".into(),
        labels: vec!["a.b".into()],
        notes: vec!["n".into()],
        dropped_notes: 4,
    };
    let finalize = FinalizeArgs { flow: 7, step: 2, outermost: true, trace: BoundedString::truncating("t") };
    let wrap = WrapArgs { exit: 3, max_len: 6, trace_prefix: BoundedString::truncating("p") };
    vec![
        ("Continuation", borsh::to_vec(&cont).unwrap()),
        ("FinalizeArgs", borsh::to_vec(&finalize).unwrap()),
        ("WrapArgs", borsh::to_vec(&wrap).unwrap()),
        ("FlowOutcome::Done", borsh::to_vec(&FlowOutcome::Done { value: vec![1], exit: 4 }).unwrap()),
        ("FlowOutcome::Failed", borsh::to_vec(&FlowOutcome::Failed { error: vec![2], exit: 5 }).unwrap()),
        (
            "drain::Entry",
            borsh::to_vec(&Entry {
                record: InFlight { id: 7, flow: "f".into(), last_step_height: 9 },
                prev: 3,
                next: 5,
            })
            .unwrap(),
        ),
        ("drain head", borsh::to_vec(&7u64).unwrap()),
    ]
}

const RECORDED: &[(&str, &str)] = &[
    (
        "Continuation",
        "070000000000000002000102030405060708090000000000000002000000010000000a00000000020000000b0000000c00000001000000740100000003000000612e6201000000010000006e0400",
    ),
    ("FinalizeArgs", "07000000000000000200010100000074"),
    ("WrapArgs", "0300060000000100000070"),
    ("FlowOutcome::Done", "0001000000010400"),
    ("FlowOutcome::Failed", "0101000000020500"),
    ("drain::Entry", "07000000000000000100000066090000000000000003000000000000000500000000000000"),
    ("drain head", "0700000000000000"),
];

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn encodings_match_the_format_version() {
    let actual: Vec<(&str, String)> = fixtures().into_iter().map(|(n, b)| (n, hex(&b))).collect();
    let recorded: Vec<(&str, String)> = RECORDED.iter().map(|(n, h)| (*n, (*h).to_owned())).collect();
    assert_eq!(
        (near_flow::FORMAT_VERSION, &actual),
        (RECORDED_FOR, &recorded),
        "an encoding changed: bump FORMAT_VERSION in near-flow-macros, then record these fixtures for it"
    );
}

type Awaited = Call<u64>;
type Typed<'a> = bound::Continuation<Carried<(&'a u64, (&'a BoundedString<3>, ()))>, Awaited, 2, 1>;

/// A continuation carrying `a` and `b`, with every other field as given, in
/// both the typed form the bound is derived from and the raw form that is
/// written and read.
fn both<'a>(
    a: &'a u64,
    b: &'a BoundedString<3>,
    trace: &str,
    label: &str,
    note: &str,
) -> (Typed<'a>, Continuation) {
    let typed = bound::Continuation {
        flow: u64::MAX,
        step: 2,
        schema: [9; 8],
        reserve: 7,
        vars: Carried((a, (b, ()))),
        caps: Caps(vec![5], PhantomData),
        trace: BoundedString::truncating(trace),
        labels: Labels(vec![label.to_owned()], PhantomData),
        notes: BoundedVec::try_from(vec![BoundedString::truncating(note)]).unwrap(),
        dropped_notes: 2,
    };
    let raw = Continuation {
        flow: u64::MAX,
        step: 2,
        schema: [9; 8],
        reserve: 7,
        vars: vec![borsh::to_vec(a).unwrap(), borsh::to_vec(b).unwrap()],
        caps: vec![5],
        trace: trace.to_owned(),
        labels: vec![label.to_owned()],
        notes: vec![note.to_owned()],
        dropped_notes: 2,
    };
    (typed, raw)
}

#[test]
fn the_typed_and_raw_continuations_encode_the_same() {
    let b = BoundedString::try_from("ab").unwrap();
    let (typed, raw) = both(&3, &b, "t", "a.near m", "n");
    assert_eq!(borsh::to_vec(&typed).unwrap(), borsh::to_vec(&raw).unwrap());
}

#[test]
fn a_continuation_filled_to_every_bound_is_exactly_its_bound() {
    let b = BoundedString::try_from("abc").unwrap();
    let (trace, label, note) = ("t".repeat(TRACE_ID_LEN), "l".repeat(LABEL_LEN), "n".repeat(MAX_LINE));
    let (typed, _) = both(&3, &b, &trace, &label, &note);
    assert_eq!(borsh::to_vec(&typed).unwrap().len(), Typed::MAX_BORSH_SIZE);
}

/// Every message between near-flow's receipts derives its bound from its
/// type, and the largest value encodes to exactly it.
#[test]
fn the_largest_messages_encode_to_their_bounds() {
    use near_flow::__private::bound::TRACE_ID_LEN;
    let finalize = FinalizeArgs {
        flow: u64::MAX,
        step: u16::MAX,
        outermost: true,
        trace: BoundedString::truncating(&"t".repeat(TRACE_ID_LEN)),
    };
    assert_eq!(borsh::to_vec(&finalize).unwrap().len(), FinalizeArgs::MAX_BORSH_SIZE);
    let wrap = WrapArgs {
        exit: u16::MAX,
        max_len: u32::MAX,
        trace_prefix: BoundedString::truncating(&"p".repeat(10_000)),
    };
    assert_eq!(borsh::to_vec(&wrap).unwrap().len(), WrapArgs::MAX_BORSH_SIZE);
}

#[test]
fn call_results_have_their_largest_encoding_as_bound() {
    use near_flow::{CallResult, Unreadable};
    let worst: CallResult<u64> = Ok(Err(Unreadable::Undecodable { len: usize::MAX }));
    assert_eq!(borsh::to_vec(&worst).unwrap().len(), <CallResult<u64> as MaxBorshSize>::MAX_BORSH_SIZE);
    assert_eq!(
        <Unreadable as MaxBorshSize>::MAX_BORSH_SIZE,
        borsh::to_vec(&Unreadable::TooLong(1)).unwrap().len()
    );
}

/// The planner charges creating finalizers and `__flow_wrap` receipts for the
/// sizes in near-flow's cost model, which must be their bounds.
#[test]
fn the_cost_model_charges_the_messages_bounds() {
    assert_eq!(FinalizeArgs::MAX_BORSH_SIZE, FINALIZE_ARGS_LEN);
    assert_eq!(WrapArgs::MAX_BORSH_SIZE, WRAP_ARGS_LEN);
}
