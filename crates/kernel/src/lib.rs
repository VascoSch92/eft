//! Meet, scheduler, budget, continue rule, the state machines of a call
//! and of a candidate, the score of a replayed policy, and the windows of
//! training, as pure functions.

mod allow;
mod budget;
mod call;
mod cand;
mod decide;
mod schedule;
mod score;
mod turn;
mod windows;

pub use allow::covers;
pub use budget::{Budget, Next, Vetoes, keep_going};
pub use call::State;
pub use cand::{CandStep, cand_next, tells_why};
pub use decide::{admits, counts_as, decide, meet};
pub use schedule::{Schedule, conflict, schedule, undeclared, within};
pub use score::{CHECKS, DENIED_BY_YOU, Effect, Said, checks, effect, said};
pub use turn::{
    Action, Answer, GateSettings, Grant, Proposal, Rejected, ToolOutput, Turn, TurnInput,
};
pub use windows::{Sizes, Window, windows};
