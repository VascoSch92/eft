//! The `eft` command-line interface.

use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[cfg(unix)]
mod call;
mod cand_cli;
#[cfg(unix)]
mod control_cli;
#[cfg(unix)]
mod copy;
#[cfg(unix)]
mod ctrl_c;
mod init;
#[cfg(unix)]
mod latex;
#[cfg(unix)]
mod lines;
mod list_cli;
mod log_cli;
#[cfg(unix)]
mod markdown;
#[cfg(unix)]
mod overview;
#[cfg(unix)]
mod run_cli;
#[cfg(unix)]
mod secret_cli;
#[cfg(unix)]
mod start;
#[cfg(unix)]
mod story;
#[cfg(unix)]
mod text;
#[cfg(unix)]
mod view;

/// The exit codes, for `--help`.
macro_rules! exit_codes {
    () => {
        "Exit codes:
  0  ok
  1  error
  2  usage error
  3  stopped by you: Ctrl-C left eft run
  4  eft log verify found the log broken"
    };
}
pub(crate) use exit_codes;

/// A plugin-based agent harness.
#[derive(Parser)]
#[command(
    name = "eft",
    version,
    after_help = concat!(
        "Example:\n  eft log show conv_01JE7Q --inline-blobs\n\n",
        exit_codes!()
    )
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Take what this eft ships into the agent's source.
    Bump(cand_cli::BumpArgs),
    /// Make, check and remove candidates: changes to the agent.
    Cand(cand_cli::CandArgs),
    /// See the conversations, the envs and the versions of the agent.
    #[cfg(unix)]
    Control(control_cli::ControlArgs),
    /// Make the agent's source, ~/.eft/source, and the store.
    Init(init::InitArgs),
    /// List the conversations.
    List(list_cli::ListArgs),
    /// Show, verify and tail conversation logs.
    Log(log_cli::LogArgs),
    /// Run an earlier version of the agent, or the latest again.
    Rollback(cand_cli::RollbackArgs),
    /// Chat with the agent in the terminal.
    #[cfg(unix)]
    Run(run_cli::RunArgs),
    /// Set, list and delete secrets.
    #[cfg(unix)]
    Secret(secret_cli::SecretArgs),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Bump(args) => cand_cli::bump(args),
        Command::Cand(args) => cand_cli::run(args),
        #[cfg(unix)]
        Command::Control(args) => control_cli::run(args),
        Command::Init(args) => init::run(args),
        Command::List(args) => list_cli::run(args),
        Command::Log(args) => log_cli::run(args),
        Command::Rollback(args) => cand_cli::rollback(args),
        #[cfg(unix)]
        Command::Run(args) => run_cli::run(args),
        #[cfg(unix)]
        Command::Secret(args) => secret_cli::run(args),
    }
}
