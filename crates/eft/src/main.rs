//! The `eft` command-line interface.

use std::process::ExitCode;

use clap::{Parser, Subcommand};

mod init;
mod list_cli;
mod log_cli;
#[cfg(unix)]
mod markdown;
#[cfg(unix)]
mod run_cli;
#[cfg(unix)]
mod secret_cli;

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
    /// Make the agent's source, ~/.eft/source, and the store.
    Init(init::InitArgs),
    /// List the conversations.
    List(list_cli::ListArgs),
    /// Show, verify and tail conversation logs.
    Log(log_cli::LogArgs),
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
        Command::Init(args) => init::run(args),
        Command::List(args) => list_cli::run(args),
        Command::Log(args) => log_cli::run(args),
        #[cfg(unix)]
        Command::Run(args) => run_cli::run(args),
        #[cfg(unix)]
        Command::Secret(args) => secret_cli::run(args),
    }
}
