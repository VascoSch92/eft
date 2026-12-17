//! Why a turn stopped without ending.

use std::fmt;

use kernel::Rejected;

use crate::Violation;

/// Why a turn stopped without ending: the loop can't go on safely. The
/// next [`AgentLoop::turn`](crate::AgentLoop::turn) recovers the
/// conversation from its log first.
#[derive(Debug)]
pub enum Error {
    Log(event_log::Error),
    /// The kernel refused an input: a bug in the loop.
    Kernel(Rejected),
    Violation(Violation),
    /// No adapter is loaded under the model's key.
    NoAdapter(String),
    /// Two tools have this name.
    DuplicateTool(String),
    /// A finite cost budget: nothing meters cost yet, so it could not be
    /// kept. Set `cost_micro_usd` to
    /// [`Budget::UNLIMITED`](kernel::Budget::UNLIMITED).
    CostNotMetered,
    /// An unlimited `model_calls` budget: it is what bounds every turn, so
    /// it must be a real limit.
    UnlimitedModelCalls,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Log(e) => write!(f, "log: {e}"),
            Error::Kernel(r) => write!(f, "the kernel refused an input: {r:?}"),
            Error::Violation(v) => v.fmt(f),
            Error::NoAdapter(key) => write!(f, "no model adapter `{key}`"),
            Error::DuplicateTool(name) => write!(f, "two tools are named `{name}`"),
            Error::CostNotMetered => {
                write!(f, "a cost budget can't be kept yet: nothing meters cost")
            }
            Error::UnlimitedModelCalls => write!(f, "the model_calls budget must be a real limit"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Log(e) => Some(e),
            Error::Violation(v) => Some(v),
            _ => None,
        }
    }
}

impl From<event_log::Error> for Error {
    fn from(e: event_log::Error) -> Self {
        Error::Log(e)
    }
}

impl From<Rejected> for Error {
    fn from(r: Rejected) -> Self {
        Error::Kernel(r)
    }
}

impl From<Violation> for Error {
    fn from(v: Violation) -> Self {
        Error::Violation(v)
    }
}
