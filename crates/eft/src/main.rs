//! The `eft` command-line interface.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

mod log_cli;
#[cfg(unix)]
mod run_cli;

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
    /// The store root [default: ~/.eft/store].
    #[arg(long, global = true, value_name = "DIR")]
    root: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show, verify and tail conversation logs.
    Log(log_cli::LogArgs),
    /// Chat with the agent in the terminal.
    #[cfg(unix)]
    Run(run_cli::RunArgs),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let Some(root) = cli.root.or_else(log::default_root) else {
        eprintln!("eft: HOME is not set; pass --root DIR");
        return ExitCode::FAILURE;
    };
    match cli.command {
        Command::Log(args) => log_cli::run(&root, args),
        #[cfg(unix)]
        Command::Run(args) => run_cli::run(args),
    }
}
