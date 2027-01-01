//! A counter whose `double` flow reads the count with a cross-contract call,
//! to itself so that one deployment is enough, and then adds it.

use near_sdk::{PanicOnDefault, env, near};

/// The view that `double` calls.
#[near_flow::ext(ext_counter)]
pub trait Counter {
    /// The count.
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

    /// Reads the count with a cross-contract call, then adds what it read.
    pub async fn double(&mut self) -> Option<u64> {
        // Other transactions can run while this call is in flight.
        let Ok(Ok(count)) = ext_counter::ext_awaitable(env::current_account_id()).get().await else {
            return None;
        };
        // So add to the count as it is now, rather than overwrite it with
        // `count * 2`, which would lose an `increment` made in the meantime.
        self.count += count;
        Some(self.count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use near_flow::FlowTester;

    #[test]
    fn double_doubles_the_count() {
        let mut contract = Contract::new();
        contract.increment();
        let mut t = FlowTester::new(contract);
        let run = t.start(|c| c.double());
        run.resolve(0, Ok(near_sdk::serde_json::json!(1)));
        t.settle();
        assert_eq!(run.result::<Option<u64>>(), Some(Some(2)));
    }

    #[test]
    fn an_increment_during_the_call_is_kept() {
        let mut contract = Contract::new();
        contract.increment();
        let mut t = FlowTester::new(contract);
        let run = t.start(|c| c.double());
        // Lands between `double`'s call and its result.
        t.interleave(|c| c.increment());
        run.resolve(0, Ok(near_sdk::serde_json::json!(1)));
        t.settle();
        assert_eq!(run.result::<Option<u64>>(), Some(Some(3)));
    }

    #[test]
    fn a_failed_read_changes_nothing() {
        let mut contract = Contract::new();
        contract.increment();
        let mut t = FlowTester::new(contract);
        let run = t.start(|c| c.double());
        run.revert(0);
        t.settle();
        assert_eq!(run.result::<Option<u64>>(), Some(None));
        assert_eq!(t.contract().get(), 1);
    }
}
