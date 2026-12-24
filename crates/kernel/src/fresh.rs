//! Fresh runs: whether an environment may run where the owner said, and
//! how a run ended (docs/17, "Fresh runs").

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
