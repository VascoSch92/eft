//! `eft train`: the agent trains itself, with the plugins that the source's
//! `train.toml` names.

use std::process::ExitCode;

use clap::Args;
use harness::{Error, FileSecrets, Trained};
use versions::Versions;

use crate::cand_cli::{done, landed, listed};

#[derive(Args)]
pub struct TrainArgs {
    /// Train one step, and end.
    #[arg(long, required = true)]
    once: bool,
    /// Build what the agent wrote without a sandbox, where eft has none
    /// for a build: on every system but macOS.
    #[arg(long)]
    unconfined: bool,
}

pub fn run(args: TrainArgs) -> ExitCode {
    done(train(args))
}

fn train(args: TrainArgs) -> Result<(), String> {
    let source = harness::default_source().ok_or("HOME is not set")?;
    let path = harness::default_secrets().ok_or("HOME is not set")?;
    let secrets = FileSecrets::open(&path).map_err(|e| e.to_string())?;
    let trained = harness::train(&source, Box::new(secrets), args.unconfined);
    let trained = trained.map_err(|e| match e {
        Error::Unconfined => format!("{e}; --unconfined builds it without one"),
        e => e.to_string(),
    });
    match trained? {
        Trained::Waits { has, needs } => println!(
            "Nothing is trained yet: the gate has {has} of the {needs} conversations it needs. \
             A conversation counts if you were asked about a call in it."
        ),
        Trained::NoFailure => println!(
            "There is nothing to learn: the agent already decides as you did, in every \
             conversation it may learn from."
        ),
        Trained::Tried(tried, crash) => {
            if tried.is_empty() {
                println!("No candidate was made: the search found nothing to try.");
            }
            let versions = Versions::open(&source).map_err(|e| e.to_string())?;
            let ledger = harness::ledger(&source).map_err(|e| e.to_string())?;
            for t in tried {
                println!("Tried {}.", t.param);
                match t.tag {
                    Some(tag) => landed(&versions, &ledger, &t.id.0, &tag)?,
                    None => {
                        let state = listed(t.state, t.reason.as_deref(), 0);
                        println!("Candidate {} is {state}.", t.id.0);
                    }
                }
            }
            if let Some(crash) = crash {
                return Err(crash.to_string());
            }
        }
    }
    Ok(())
}
