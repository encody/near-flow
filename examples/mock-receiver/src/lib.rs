//! A NEP-141 receiver for sandbox tests. `msg` picks its answer:
//! `"keep"` uses everything, `"return:N"` returns N as unused (trailing
//! spaces, padding a long `msg`, are ignored), `"panic"`
//! reverts, and `"garbage"` answers with something that isn't an amount.

use near_sdk::json_types::U128;
use near_sdk::serde_json::{json, Value};
use near_sdk::{env, near, AccountId};

#[near(contract_state)]
#[derive(Default)]
pub struct MockReceiver {}

#[near]
impl MockReceiver {
    pub fn ft_on_transfer(&mut self, sender_id: AccountId, amount: U128, msg: String) -> Value {
        let _ = (sender_id, amount);
        match msg.as_str() {
            "keep" => json!(U128(0)),
            "panic" => env::panic_str("the receiver panicked"),
            "garbage" => json!({ "not": "an amount" }),
            other => match other.strip_prefix("return:").and_then(|n| n.trim_end().parse::<u128>().ok()) {
                Some(n) => json!(U128(n)),
                None => env::panic_str("unknown msg"),
            },
        }
    }
}
