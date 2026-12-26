//! `eft list`: the conversations in a store.

use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Args;
use event_log::{JsonlStore, LogStore};
use serde_json::json;
use types::{Body, ConversationId, ConversationState, Timestamp};

use crate::exit_codes;
use crate::text::clean_line;

/// Events read from the store at a time.
const PAGE: u64 = 256;

#[derive(Args)]
#[command(after_help = concat!(
    "Examples:\n",
    "  eft list\n",
    "  eft list --json | jq -r .id\n\n",
    "The latest comes first. The state is the last one in the log, so a\n",
    "conversation whose eft was killed still says that it runs.\n\n",
    exit_codes!()
))]
pub struct ListArgs {
    /// The store [default: ~/.eft/store].
    #[arg(long, value_name = "DIR")]
    store: Option<PathBuf>,
    /// One JSON object per line: id, state, last_activity, workspace.
    #[arg(long)]
    json: bool,
}

/// What `list` says of a conversation.
struct Row {
    id: String,
    state: ConversationState,
    last_activity: Timestamp,
    /// `None` for a log that does not start with `conversation.started`.
    workspace: Option<String>,
}

pub fn run(args: ListArgs) -> ExitCode {
    let Some(root) = args.store.or_else(event_log::default_store) else {
        eprintln!("eft: HOME is not set; pass --store DIR");
        return ExitCode::FAILURE;
    };
    if !root.is_dir() {
        eprintln!("eft: there is no store at {}", root.display());
        return ExitCode::FAILURE;
    }
    let store = JsonlStore::new(root);
    let ids = match store.conversations() {
        Ok(ids) => ids,
        Err(e) => {
            eprintln!("eft: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut rows = Vec::new();
    let mut code = ExitCode::SUCCESS;
    for id in ids {
        match row(&store, &id) {
            Ok(row) => rows.extend(row),
            // The others are still listed.
            Err(e) => {
                eprintln!("eft: {}: {e}", id.0);
                code = ExitCode::FAILURE;
            }
        }
    }
    rows.sort_by(|a, b| (b.last_activity, &a.id).cmp(&(a.last_activity, &b.id)));
    match print(&rows, args.json) {
        // Stdout was closed, as by `| head`: not an error.
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => {
            eprintln!("eft: {e}");
            ExitCode::FAILURE
        }
        _ => code,
    }
}

/// What the log of `id` says, or `None` for a log with no event.
fn row(store: &JsonlStore, id: &ConversationId) -> event_log::Result<Option<Row>> {
    let head = store.head(id)?;
    let Some(last) = store.read(id, head, 1)?.pop() else {
        return Ok(None);
    };
    let workspace = match store.read(id, 1, 1)?.pop().map(|e| e.body) {
        Some(Body::ConversationStarted(started)) => Some(started.workspace),
        _ => None,
    };
    // The last state, from the end of the log back. One that had no turn
    // yet has none, and is idle.
    let mut state = ConversationState::Idle;
    let mut end = head;
    while end > 0 {
        let start = end.saturating_sub(PAGE - 1).max(1);
        let page = store.read(id, start, (end - start + 1) as u32)?;
        let found = page.into_iter().rev().find_map(|e| match e.body {
            Body::ConversationState(state) => Some(state),
            _ => None,
        });
        if let Some(found) = found {
            state = found;
            break;
        }
        end = start - 1;
    }
    Ok(Some(Row {
        id: id.0.clone(),
        state,
        last_activity: last.ts,
        workspace,
    }))
}

/// A state in words, as `eft run` words them.
pub(crate) fn words(state: &ConversationState) -> String {
    match state {
        ConversationState::Running { step } => format!("running, step {step}"),
        ConversationState::AwaitingAnswer => "waiting for your answer".into(),
        ConversationState::Recovering => "recovering".into(),
        ConversationState::Idle | ConversationState::Ended { .. } => "idle".into(),
    }
}

fn print(rows: &[Row], json: bool) -> io::Result<()> {
    let mut out = BufWriter::new(io::stdout().lock());
    let ids = rows.iter().map(|r| r.id.len()).max().unwrap_or(0);
    let states = rows
        .iter()
        .map(|r| words(&r.state).len())
        .max()
        .unwrap_or(0);
    for r in rows {
        if json {
            let line = json!({
                "id": r.id,
                "state": r.state,
                "last_activity": r.last_activity.to_string(),
                "workspace": r.workspace,
            });
            writeln!(out, "{line}")?;
        } else {
            writeln!(
                out,
                "{:ids$}  {:states$}  {}  {}",
                r.id,
                words(&r.state),
                r.last_activity,
                clean_line(r.workspace.as_deref().unwrap_or("-")),
            )?;
        }
    }
    out.flush()
}
