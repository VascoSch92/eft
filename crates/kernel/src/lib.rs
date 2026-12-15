//! Meet, scheduler, gate, budget, continue rule, and the call and candidate state machines, as pure functions.

mod schedule;

pub use schedule::{Schedule, conflict, schedule, undeclared, within};
