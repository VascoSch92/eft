//! `eft cand`, `eft rollback` and `eft bump`: the changes that wait for the
//! gate, the version of the agent that runs, and what a new eft ships.

use std::io::{IsTerminal, Write, stdin, stdout};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Subcommand};
use event_log::Integrity;
use types::{CandId, CandState};
use versions::{Ledger, Versions};

use crate::exit_codes;

#[derive(Args)]
#[command(after_help = concat!(
    "Examples:\n",
    "  eft cand new\n",
    "  eft cand submit 3f9a1c2e\n\n",
    "A candidate is a branch of the agent's source, cand/<id>, with a directory\n",
    "of its own. Change and commit there. `submit` checks the candidate and, if\n",
    "it passes, moves main to it and tags it. A candidate may change eft.toml's\n",
    "[plugins] and the crates of plugins that eft does not ship, and may take no\n",
    "policy out. An `eft run` that is open keeps its version until it is started\n",
    "again. What happens to a candidate is written to the ledger, in the store:\n",
    "`show` reads it.\n\n",
    "With a train.toml on main, a candidate must also do better on conversations\n",
    "that are held back. If not, all it says is `rejected`. What was measured is\n",
    "in the store, in gate/log. A candidate that is deferred waits for more\n",
    "conversations: submit it again.\n\n",
    "A candidate that changes a gated plugin lands only with your yes: `review`\n",
    "shows what it changes and asks you. With no answer in a week, it is\n",
    "rejected.\n\n",
    exit_codes!()
))]
pub struct CandArgs {
    #[command(subcommand)]
    command: Cand,
}

#[derive(Subcommand)]
enum Cand {
    /// Make a candidate, and say where to change it.
    New,
    /// List the candidates: id, commit, state and directory.
    List,
    /// Check a candidate and, if it passes, make it the agent.
    Submit {
        /// The candidate's id, as `eft cand list` shows it.
        id: String,
    },
    /// Show what happened to a candidate: each state it came to.
    Show {
        /// The candidate's id. One that landed or was removed is still shown.
        id: String,
    },
    /// Show what a candidate changes, and answer whether it lands.
    Review {
        /// The id of a candidate that is asking, as `eft cand list` shows it.
        id: String,
    },
    /// Remove a candidate: its branch and its directory.
    Drop {
        /// The candidate's id, as `eft cand list` shows it.
        id: String,
    },
}

#[derive(Args)]
#[command(after_help = concat!(
    "Examples:\n",
    "  eft rollback h/2026-12-21.1\n",
    "  eft rollback main\n\n",
    "main keeps every commit, so nothing is lost: `eft rollback main` runs the\n",
    "latest again. What lands while the agent is rolled back lands on main and\n",
    "does not run before that.\n\n",
    exit_codes!()
))]
pub struct RollbackArgs {
    /// A tag such as h/2026-12-21.1, any commit that main has, or `main`.
    version: String,
}

#[derive(Args)]
#[command(after_help = concat!(
    "Example:\n",
    "  eft bump\n\n",
    "After you install a new eft, the agent's source still has what the old\n",
    "one shipped. This takes the new compiler pin, wit/ and default plugins\n",
    "into it, as one commit on main. A plugin of yours that no longer builds\n",
    "or loads with them is bound no more, and eft says which: `eft rollback`\n",
    "runs the version before.\n\n",
    exit_codes!()
))]
pub struct BumpArgs {}

pub fn bump(_: BumpArgs) -> ExitCode {
    let bump = || -> Result<(), String> {
        let (source, versions) = open()?;
        let said = |e: versions::Error| e.to_string();
        let Some(bumped) = harness::bump(&source).map_err(|e| e.to_string())? else {
            println!("The agent's source has what this eft ships.");
            return Ok(());
        };
        let commit = &bumped.commit.0;
        let commit = commit.get(..12).unwrap_or(commit);
        println!("Took what this eft ships: main is at {commit}.");
        for (name, why) in &bumped.unbound {
            println!("Unbound `{name}`, which no longer works: {why}");
        }
        if versions.head().map_err(said)? != bumped.commit {
            println!("The agent is rolled back: `eft rollback main` runs the latest.");
        }
        Ok(())
    };
    done(bump())
}

/// The agent's source, opened.
fn open() -> Result<(PathBuf, Versions), String> {
    let source = harness::default_source().ok_or("HOME is not set")?;
    let versions = Versions::open(&source).map_err(|e| e.to_string())?;
    Ok((source, versions))
}

pub(crate) fn done(result: Result<(), String>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("eft: {e}");
            ExitCode::FAILURE
        }
    }
}

pub fn run(args: CandArgs) -> ExitCode {
    done(cand(args.command))
}

fn cand(command: Cand) -> Result<(), String> {
    let (source, versions) = open()?;
    let said = |e: versions::Error| e.to_string();
    let ledger = harness::ledger(&source).map_err(|e| e.to_string())?;
    match command {
        Cand::New => {
            // Next to the source: `~/.eft/candidates/<id>`.
            let dir = source
                .parent()
                .ok_or("the source has no parent directory")?;
            let cand = versions
                .new_candidate(Some(&dir.join("candidates")), &ledger)
                .map_err(said)?;
            let (id, dir) = (cand.id.0, cand.dir.unwrap_or_default());
            println!(
                "Made candidate {id}. Change and commit in:\n  {}",
                dir.display()
            );
            println!("Then:\n  eft cand submit {id}");
        }
        Cand::List => {
            versions.expire(&ledger).map_err(said)?;
            for cand in versions.candidates(&ledger).map_err(said)? {
                let state = listed(cand.state, cand.rejected.as_deref(), cand.superseded);
                let dir = cand.dir.unwrap_or_default();
                let commit = cand.commit.0.get(..12).unwrap_or(&cand.commit.0);
                println!("{}  {commit}  {state}  {}", cand.id.0, dir.display());
            }
        }
        Cand::Submit { id } => {
            // What makes this fail makes the submit fail, which says why.
            for name in harness::unmatched_params(&source).unwrap_or_default() {
                eprintln!("eft: train.toml: [params] names `{name}`, and main has no such plugin");
            }
            let tag = harness::submit(&source, &CandId(id.clone())).map_err(|e| e.to_string())?;
            landed(&versions, &ledger, &id, &tag)?;
        }
        Cand::Review { id } => {
            // The answer is yours: what the agent runs has no terminal.
            if !stdin().is_terminal() || !stdout().is_terminal() {
                return Err("a review needs a terminal: the answer is yours to type".into());
            }
            let review = harness::review(&source, &CandId(id.clone()));
            let review = review.map_err(|e| e.to_string())?;
            println!("{}\n{}\n", review.diff, review.files);
            // Nothing typed before the question answers it.
            #[cfg(unix)]
            // SAFETY: tcflush takes no pointers.
            unsafe {
                libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH);
            }
            print!("Candidate {id} passed the gate. Land this on main? [y/n] ");
            stdout().flush().map_err(|e| e.to_string())?;
            let mut line = String::new();
            stdin().read_line(&mut line).map_err(|e| e.to_string())?;
            let yes = match line.trim() {
                "y" | "yes" => true,
                "n" | "no" => false,
                _ => return Err("that is no answer: the candidate still waits for one".into()),
            };
            match harness::answer(&source, review, yes).map_err(|e| e.to_string())? {
                Some(tag) => landed(&versions, &ledger, &id, &tag)?,
                None => println!("Candidate {id} is rejected."),
            }
        }
        Cand::Show { id } => {
            // A line that was changed says nothing of what happened.
            if let Integrity::Broken(at) = ledger.verify().map_err(said)? {
                let why = format!("the ledger was changed, at its line {}", at.seq);
                return Err(why);
            }
            versions.expire(&ledger).map_err(said)?;
            let history = ledger.history(&CandId(id.clone())).map_err(said)?;
            if history.is_empty() {
                return Err(format!("the ledger has no candidate `{id}`"));
            }
            for line in history {
                let commit = line.change.commit.map(|c| c.0).unwrap_or_default();
                let commit = commit.get(..12).unwrap_or(&commit);
                let why = line.change.reason.map(|why| format!("  {why}"));
                let (state, why) = (line.change.state.name(), why.unwrap_or_default());
                println!("{}  {state:<10}  {commit}{why}", line.at);
            }
        }
        Cand::Drop { id } => {
            let id = CandId(id);
            versions.drop_candidate(&id, &ledger).map_err(said)?;
            println!("Removed candidate {}.", id.0);
        }
    }
    Ok(())
}

/// Says that a candidate landed, and what is left to know.
pub(crate) fn landed(
    versions: &Versions,
    ledger: &Ledger,
    id: &str,
    tag: &str,
) -> Result<(), String> {
    let said = |e: versions::Error| e.to_string();
    println!("Candidate {id} passed. It is on main, as {tag}.");
    if std::env::current_dir().is_err() {
        println!("You are in its directory, which is gone now: `cd` out of it.");
    }
    let all = versions.candidates(ledger).map_err(said)?;
    if let Some(dir) = all.into_iter().find(|c| c.id.0 == id).and_then(|c| c.dir) {
        let dir = dir.display();
        println!("Its directory holds more than what landed, and stays:\n  {dir}");
    }
    let main = versions.resolve("refs/heads/main").map_err(said)?;
    if versions.head().map_err(said)? != main {
        println!("The agent is rolled back: `eft rollback main` runs the latest.");
    }
    Ok(())
}

/// Where a candidate is, as `eft cand list` says it. How often `main`
/// moved under it is said in any state: the others wait for it (W5).
pub(crate) fn listed(state: CandState, rejected: Option<&str>, superseded: u32) -> String {
    let at = match (state, rejected) {
        (CandState::Rejected, Some(why)) => format!("rejected: {why}"),
        (state, _) => state.name().to_string(),
    };
    match superseded {
        0 => at,
        n if state == CandState::Superseded => format!("superseded {n} times"),
        n => format!("superseded {n} times, {at}"),
    }
}

pub fn rollback(args: RollbackArgs) -> ExitCode {
    let roll = || -> Result<(), String> {
        let (_, versions) = open()?;
        let said = |e: versions::Error| e.to_string();
        let commit = versions.rollback(&args.version).map_err(said)?;
        let main = versions.resolve("refs/heads/main").map_err(said)?;
        let hash = commit.0.get(..12).unwrap_or(&commit.0);
        if commit == main {
            println!("The agent is at {hash}, the latest of main.");
        } else {
            println!("The agent is at {hash}. `eft rollback main` runs the latest again.");
        }
        Ok(())
    };
    done(roll())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_says_how_often_main_moved_under_a_candidate_in_any_state() {
        use CandState::*;
        for (state, why, n, said) in [
            (Draft, None, 0, "draft"),
            (Superseded, None, 0, "superseded"),
            (Superseded, None, 2, "superseded 2 times"),
            (Draft, None, 3, "superseded 3 times, draft"),
            (Rejected, Some("it x"), 0, "rejected: it x"),
            (
                Rejected,
                Some("it x"),
                3,
                "superseded 3 times, rejected: it x",
            ),
            (RolledBack, None, 0, "rolled-back"),
        ] {
            assert_eq!(listed(state, why, n), said);
        }
    }
}
