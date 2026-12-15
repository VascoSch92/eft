//! Meet, scheduler, gate, budget, continue rule, and the call and candidate state machines, as pure functions.

mod budget;
mod decide;
mod schedule;

pub use budget::{Budget, Next, Vetoes, keep_going};
pub use decide::{admits, counts_as, decide, meet};
pub use schedule::{Schedule, conflict, schedule, undeclared, within};
