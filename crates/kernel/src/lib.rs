//! Meet, scheduler, gate, budget, continue rule, and the call and candidate state machines, as pure functions.

mod budget;

pub use budget::{Budget, Next, Vetoes, keep_going, may_call_model};
