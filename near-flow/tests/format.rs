//! Guards `FORMAT_VERSION`: changing how near-flow encodes a message fails
//! here until the version in `near-flow-macros` is bumped and these fixtures
//! are recorded again. The drain's storage records count too: new code reads
//! the records old code wrote when `drain::assert_drained()` checks an
//! upgrade.

use near_flow::__private::{borsh, Continuation, FinalizeArgs, FlowOutcome, WrapArgs};
use near_flow::drain::InFlight;

const RECORDED_FOR: u32 = 1;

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
    };
    let finalize = FinalizeArgs { flow: 7, step: 2, outermost: true, trace: "t".into() };
    let wrap = WrapArgs { exit: 3, trace_prefix: "p".into() };
    vec![
        ("Continuation", borsh::to_vec(&cont).unwrap()),
        ("FinalizeArgs", borsh::to_vec(&finalize).unwrap()),
        ("WrapArgs", borsh::to_vec(&wrap).unwrap()),
        ("FlowOutcome::Done", borsh::to_vec(&FlowOutcome::Done { value: vec![1], exit: 4 }).unwrap()),
        ("FlowOutcome::Failed", borsh::to_vec(&FlowOutcome::Failed { error: vec![2], exit: 5 }).unwrap()),
        (
            "drain::InFlight",
            borsh::to_vec(&InFlight { id: 7, flow: "f".into(), last_step_height: 9 }).unwrap(),
        ),
        ("drain index", borsh::to_vec(&vec![7u64]).unwrap()),
    ]
}

const RECORDED: &[(&str, &str)] = &[
    (
        "Continuation",
        "070000000000000002000102030405060708090000000000000002000000010000000a00000000020000000b0000000c00000001000000740100000003000000612e6201000000010000006e",
    ),
    ("FinalizeArgs", "07000000000000000200010100000074"),
    ("WrapArgs", "03000100000070"),
    ("FlowOutcome::Done", "0001000000010400"),
    ("FlowOutcome::Failed", "0101000000020500"),
    ("drain::InFlight", "070000000000000001000000660900000000000000"),
    ("drain index", "010000000700000000000000"),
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
