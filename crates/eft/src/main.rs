//! The `eft` command-line interface.

use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{CommandFactory, Parser, Subcommand};

#[cfg(unix)]
mod ask;
#[cfg(unix)]
mod axolotl;
#[cfg(unix)]
mod call;
mod cand_cli;
#[cfg(unix)]
mod control_cli;
#[cfg(unix)]
mod copy;
#[cfg(unix)]
mod ctrl_c;
#[cfg(unix)]
mod graph;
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
mod mcp_cli;
#[cfg(unix)]
mod names;
#[cfg(unix)]
mod overview;
#[cfg(unix)]
mod recent;
#[cfg(unix)]
mod rename;
#[cfg(unix)]
mod run_cli;
#[cfg(unix)]
mod secret_cli;
#[cfg(unix)]
mod settings;

mod skill;
#[cfg(unix)]
mod start;
#[cfg(unix)]
mod story;
#[cfg(unix)]
mod stream;
#[cfg(unix)]
mod text;
#[cfg(unix)]
mod train_cli;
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
    args_conflicts_with_subcommands = true,
    after_help = concat!(
        "Examples:\n",
        "  eft\n",
        "  eft run 'Why does the build fail?'\n",
        "  eft log show conv_01JE7Q --inline-blobs\n\n",
        "With no command, in a terminal, eft opens its screen: a box to start a\n",
        "conversation, and a card for each page. Archive has the conversations,\n",
        "Data what they give to train the agent on, Versions the versions of the\n",
        "agent, and Plugins those it runs with. The last row says what the keys\n",
        "do. A click works too, and a drag over a conversation copies its text.\n",
        "[⚙] above the card of Data, or s, opens the agent's settings.\n\n",
        exit_codes!()
    )
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// With no command: the store to show [default: ~/.eft/store].
    #[arg(long, value_name = "DIR")]
    store: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Command {
    /// Take what this eft ships into the agent's source.
    Bump(cand_cli::BumpArgs),
    /// Make, check and remove candidates: changes to the agent.
    Cand(cand_cli::CandArgs),
    /// Make the agent's source, ~/.eft/source, and the store.
    Init(init::InitArgs),
    /// List the conversations.
    List(list_cli::ListArgs),
    /// Show, verify and tail conversation logs.
    Log(log_cli::LogArgs),
    /// Add, list and remove MCP servers, whose tools the agent uses.
    #[cfg(unix)]
    Mcp(mcp_cli::McpArgs),
    /// Run an earlier version of the agent, or the latest again.
    Rollback(cand_cli::RollbackArgs),
    /// Chat with the agent in the terminal.
    #[cfg(unix)]
    Run(run_cli::RunArgs),
    /// Set, list and delete secrets.
    #[cfg(unix)]
    Secret(secret_cli::SecretArgs),
    /// Have the agent change itself, from what you allowed and denied.
    #[cfg(unix)]
    Train(train_cli::TrainArgs),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let Some(command) = cli.command else {
        return alone(cli.store);
    };
    match command {
        Command::Bump(args) => cand_cli::bump(args),
        Command::Cand(args) => cand_cli::run(args),
        Command::Init(args) => init::run(args),
        Command::List(args) => list_cli::run(args),
        Command::Log(args) => log_cli::run(args),
        #[cfg(unix)]
        Command::Mcp(args) => mcp_cli::run(args),
        Command::Rollback(args) => cand_cli::rollback(args),
        #[cfg(unix)]
        Command::Run(args) => run_cli::run(args),
        #[cfg(unix)]
        Command::Secret(args) => secret_cli::run(args),
        #[cfg(unix)]
        Command::Train(args) => train_cli::run(args),
    }
}

/// `eft` with no command: its screen, or its help where there is no
/// terminal to show it on.
fn alone(store: Option<PathBuf>) -> ExitCode {
    #[cfg(unix)]
    if store.is_some() || io::stdin().is_terminal() && io::stdout().is_terminal() {
        return control_cli::run(store);
    }
    let _ = store;
    eprint!("{}", Cli::command().render_help());
    ExitCode::from(2)
}
