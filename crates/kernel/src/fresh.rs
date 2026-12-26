//! Fresh runs: whether an environment may run where the owner said, whether
//! the check of a task can be trusted there, and how a run ended (docs/17,
//! "Fresh runs").

use std::fmt;

use types::{EndReason, RunEnd};

/// The requirement of an environment whose commands get answers from a
/// file: no program runs. It stands alone.
const SCRIPTED: &str = "scripted";

/// Before the name of a host that an environment asks for.
const HOST: &str = "host:";

/// What a provider can enforce, as it declares it. What it can't is
/// refused, since nobody is there to ask (docs/14).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    /// False for one that only plays back answers.
    pub runs_programs: bool,
    /// It can hold a run to a list of hosts. One that can't holds every
    /// run to no network at all.
    pub network_allowlist: bool,
    /// It holds a run to its memory.
    pub resource_limits: bool,
}

/// Where a run may go: the provider that the owner chose, and what the
/// recipe allows on it.
#[derive(Clone, Copy, Debug)]
pub struct Offer<'a> {
    pub can: Capabilities,
    /// The runtimes, each with what the recipe says that it has.
    pub runtimes: &'a [(String, Vec<String>)],
    pub hosts: &'a [String],
}

/// Whether an environment that `requires` these may run on `runtime`, which
/// a plugin picked: the hosts that the run may reach, or why not. The pick
/// is not trusted, and neither is what else the plugin says.
pub fn admit(requires: &[String], offer: &Offer, runtime: &str) -> Result<Vec<String>, String> {
    let scripted = requires.iter().any(|name| name == SCRIPTED);
    match (offer.can.runs_programs, scripted) {
        (false, false) => {
            return Err(format!(
                "the provider runs no programs, and takes only an environment that requires \
                 `{SCRIPTED}`"
            ));
        }
        (true, true) => {
            return Err(format!(
                "it requires `{SCRIPTED}`, and the provider runs programs"
            ));
        }
        (false, true) if requires.len() > 1 => {
            return Err(format!("`{SCRIPTED}` stands alone in what it requires"));
        }
        _ => {}
    }
    if !offer.can.resource_limits {
        return Err("the provider can't hold a run to its limits".into());
    }
    let offered = offer.runtimes.iter().find(|(name, _)| name == runtime);
    let (_, provides) = offered.ok_or_else(|| format!("no runtime of the offer is `{runtime}`"))?;
    let mut hosts = Vec::new();
    for name in requires {
        match name.strip_prefix(HOST) {
            None if provides.contains(name) => {}
            None => return Err(format!("the runtime `{runtime}` has no `{name}`")),
            Some(host) if !offer.hosts.iter().any(|h| h == host) => {
                return Err(format!("the recipe does not allow the host `{host}`"));
            }
            Some(host) if !offer.can.network_allowlist => {
                return Err(format!(
                    "it requires the host `{host}`, and the provider can't hold a run to a list \
                     of hosts"
                ));
            }
            Some(host) => hosts.push(host.to_string()),
        }
    }
    Ok(hosts)
}

/// The first of a task's `needs` that its environment does not require:
/// the two don't fit.
pub fn unmet<'a>(needs: &'a [String], requires: &[String]) -> Option<&'a String> {
    needs.iter().find(|name| !requires.contains(name))
}

/// How a run ended whose turn ended for `reason`, `late` if its time was
/// up by then. A turn that failed is a result, but not one that its time
/// cut off. Nobody but the clock stops a run.
pub fn run_end(reason: EndReason, late: bool) -> RunEnd {
    match reason {
        EndReason::StoppedByYou | EndReason::BudgetExhausted => RunEnd::Limit,
        EndReason::Failed if late => RunEnd::Limit,
        EndReason::Failed | EndReason::Completed => RunEnd::Finished,
    }
}

/// What is left for the fresh runs of one step of training.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunBudget {
    pub runs: u32,
    pub tokens: u64,
}

impl RunBudget {
    /// What is left once one more run starts. `None` if none may: a run is
    /// paid for before it starts, whatever becomes of it.
    pub fn start(self) -> Option<RunBudget> {
        let runs = self.runs.checked_sub(1)?;
        (self.tokens > 0).then_some(RunBudget { runs, ..self })
    }

    /// What is left after a run took `tokens`.
    pub fn after(self, tokens: u64) -> RunBudget {
        let tokens = self.tokens.saturating_sub(tokens);
        RunBudget { tokens, ..self }
    }
}

/// How a run ended that ended with `end` after `used` tokens. It had `left` of
/// a budget, and `own` as its own limit: where what is left was less and is
/// spent, that is what stopped it, and the run says nothing of its version.
pub fn cut_short(end: RunEnd, used: u64, left: u64, own: u64) -> RunEnd {
    match end {
        RunEnd::Limit if left < own && used >= left => RunEnd::CutShort,
        end => end,
    }
}

/// What the check of a task says of one result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grade {
    pub passed: bool,
    /// Named checks, with their result.
    pub checks: Vec<(String, bool)>,
}

/// Why a case is not run: its check did not show that it can tell a good
/// result from a bad one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exclusion {
    /// No workspace could be set up for it: why, such as an image that is not
    /// there. It says nothing of the check.
    NotSetUp(String),
    /// It gave no grade: why.
    NoGrade(String),
    /// It did not say the same each time, of this result.
    Flaky(String),
    /// It passes where nothing was done.
    StartPasses,
    /// It fails with the known fix: the named checks that do.
    FixFails(Vec<String>),
    /// No named check passes at the start, so none would show that what
    /// worked before was broken.
    NothingKept,
    /// It passes with this wrong fix.
    WrongPasses(String),
}

impl fmt::Display for Exclusion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Exclusion::NotSetUp(why) => {
                write!(f, "a workspace for the check could not be set up: {why}")
            }
            Exclusion::NoGrade(why) => write!(f, "the check gave no grade: {why}"),
            Exclusion::Flaky(of) => {
                write!(f, "the check is flaky: its grades of {of} are not the same")
            }
            Exclusion::StartPasses => f.write_str("the check passes before anything was done"),
            Exclusion::FixFails(checks) if checks.is_empty() => {
                f.write_str("the check fails with the known fix")
            }
            Exclusion::FixFails(checks) => write!(
                f,
                "the check fails with the known fix: {}",
                checks.join(", ")
            ),
            Exclusion::NothingKept => f.write_str(
                "no named check passes at the start, so none shows that what worked still does",
            ),
            Exclusion::WrongPasses(fix) => {
                write!(f, "the check passes with `{fix}`, which is wrong")
            }
        }
    }
}

/// Whether a check may grade runs: its grades of the initial files, of the
/// known fix and of each wrong one, by name. Each was graded more than once.
pub fn trusted(
    start: &[Grade],
    fixed: &[Grade],
    wrong: &[(String, Vec<Grade>)],
) -> Result<(), Exclusion> {
    let one = |of: &str, grades: &[Grade]| match grades {
        [first, rest @ ..] if !rest.is_empty() && rest.iter().all(|g| g == first) => {
            Ok(first.clone())
        }
        _ => Err(Exclusion::Flaky(of.into())),
    };
    let start = one("the initial files", start)?;
    let fixed = one("the known fix", fixed)?;
    if start.passed {
        return Err(Exclusion::StartPasses);
    }
    let failed = fixed.checks.iter().filter(|(_, passed)| !passed);
    let failed: Vec<String> = failed.map(|(name, _)| name.clone()).collect();
    if !fixed.passed || !failed.is_empty() {
        return Err(Exclusion::FixFails(failed));
    }
    let kept = |check: &&(String, bool)| check.1 && fixed.checks.contains(check);
    if !start.checks.iter().any(|check| kept(&check)) {
        return Err(Exclusion::NothingKept);
    }
    for (name, grades) in wrong {
        if one(&format!("`{name}`"), grades)?.passed {
            return Err(Exclusion::WrongPasses(name.clone()));
        }
    }
    Ok(())
}
