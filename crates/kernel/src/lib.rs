//! Meet, scheduler, gate, budget, continue rule, and the call and candidate state machines, as pure functions.

mod decide;

pub use decide::{admits, counts_as, decide, meet};
