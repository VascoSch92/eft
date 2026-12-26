//! `eft mcp`: add, list and remove the MCP servers of the agent, which are
//! in its `eft.toml`.

use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Args, Subcommand};
use harness::FileSecrets;
use versions::{KeyEntry, McpServer, Versions, check_server};

use crate::text::clean_line;
use crate::{exit_codes, secret_cli};

#[derive(Args)]
#[command(after_help = concat!(
    "Examples:\n",
    "  eft mcp add deepwiki https://mcp.deepwiki.com/mcp\n",
    "  eft mcp add github https://api.githubcopilot.com/mcp/readonly --key github\n",
    "  eft mcp list\n",
    "  eft mcp rm github\n\n",
    "The servers are in eft.toml, and each change is a commit, so `eft rollback`\n",
    "takes it back. The agent has the tool `mcp` while there is a server.\n\n",
    exit_codes!()
))]
pub struct McpArgs {
    #[command(subcommand)]
    command: McpCommand,
}

#[derive(Subcommand)]
enum McpCommand {
    /// Add a server, and ask it for its tools.
    Add {
        /// What the agent calls it: letters, digits, `-` and `_`.
        name: String,
        /// Its MCP endpoint: `https`, or `http` to this machine.
        url: String,
        /// The secret with its key, sent as `authorization: Bearer <key>`.
        /// Without a secret of that name, you are asked for its value.
        #[arg(long, value_name = "SECRET")]
        key: Option<String>,
        /// What it is for, so that the agent knows when to use it.
        #[arg(long, value_name = "TEXT")]
        about: Option<String>,
    },
    /// Print the servers, one per line: name, URL and the name of the key.
    List,
    /// Remove a server. Its secret stays.
    Rm {
        /// The server's name.
        name: String,
    },
}

pub fn run(args: McpArgs) -> ExitCode {
    let result = match harness::default_source() {
        None => Err("HOME is not set".into()),
        Some(source) => match args.command {
            McpCommand::Add {
                name,
                url,
                key,
                about,
            } => add(&source, &name, url, key, about),
            McpCommand::List => list(&source),
            McpCommand::Rm { name } => Versions::open(&source)
                .and_then(|v| v.remove_mcp(&name))
                .map(drop)
                .map_err(|e| e.to_string()),
        },
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(m) => {
            eprintln!("eft: {m}");
            ExitCode::FAILURE
        }
    }
}

fn add(
    source: &Path,
    name: &str,
    url: String,
    key: Option<String>,
    about: Option<String>,
) -> Result<(), String> {
    check_server(name, &url)?;
    let versions = Versions::open(source).map_err(|e| e.to_string())?;
    let secrets = harness::default_secrets().ok_or("HOME is not set")?;
    let open = || FileSecrets::open(&secrets).map_err(|e| e.to_string());
    if let Some(key) = &key
        && !open()?.names().any(|n| n == key)
    {
        secret_cli::set(&secrets, key)?;
    }
    let server = McpServer {
        url,
        about,
        key: key.map(KeyEntry::bearer),
    };
    versions.add_mcp(name, &server).map_err(|e| e.to_string())?;
    println!("Added {name}. Asking it for its tools.");
    let tools = harness::mcp_tools(source, Arc::new(open()?), name)
        .map_err(|e| format!("{name} is added, but gave no tools: {}", clean_line(&e)))?;
    // Its first line says how many there are.
    println!("{name}: {}", clean_line(tools.lines().next().unwrap_or("")));
    Ok(())
}

/// A closed stdout, as by `| head`, ends it quietly.
fn list(source: &Path) -> Result<(), String> {
    let read = Versions::open(source).and_then(|v| v.manifest(&v.head()?));
    let servers = read.map_err(|e| e.to_string())?.mcp;
    let mut out = io::stdout().lock();
    let written = servers
        .iter()
        .try_for_each(|(name, server)| {
            let key = server.key.as_ref().map(|k| format!("  key {}", k.secret));
            let line = format!("{name}  {}{}", server.url, key.unwrap_or_default());
            writeln!(out, "{}", clean_line(&line))
        })
        .and_then(|()| out.flush());
    match written {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(e.to_string()),
        _ => Ok(()),
    }
}
