//! Agent tool: gives a task to a sub-agent, and returns its last reply. The
//! sub-agent may read many files, and the conversation gets only the answer.
//!
//! Arguments: `{"task": "…"}`.
//!
//! It only reads: this call claims to read the workspace, and a sub-agent may
//! do only what the call that started it claims. So it can't write a file,
//! run a command or use the network, whatever [`TOOLS`] has. For another kind
//! of sub-agent, as one that reviews, copy this plugin, and change its name,
//! [`DESCRIPTION`] and [`INSTRUCTIONS`].

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/tool" });

use harness::api::log_read;
use harness::api::sub_agent;
use harness::api::types::{Retention, Risk};
use serde::Deserialize;

const DESCRIPTION: &str = "Explore the workspace: a sub-agent reads and searches the files, \
and gives you back only its answer. \
Call this first, before you read or search yourself, when you are asked how something works, \
where something is done, or what uses something, and nobody named the file. \
Reading the files yourself costs far more: all you read is sent again with every step. \
Then read yourself only the few lines that you still have to check. \
When you know the file, or one search finds it, don't use this. \
The sub-agent can't change files, run commands or use the network. \
It sees nothing of this conversation, so say in the task all it needs to know, \
and what the answer must have.";

const PARAMETERS: &str = r#"{
  "type": "object",
  "properties": {
    "task": {"type": "string", "description": "The whole task: what to find out, where to look, what you know already, and what to answer with, such as paths and line numbers."}
  },
  "required": ["task"]
}"#;

/// What the sub-agent is told before its task.
const INSTRUCTIONS: &str = "You are a sub-agent: another agent gave you the task below. \
It sees only your last message, so put all it needs in there, briefly, \
with the path and the line of what you found. \
You can only read and search the files of the workspace. \
You can't ask anyone, so decide yourself, and say what you did not find or are not sure of.";

/// The tools it has, by the names of their specs.
const TOOLS: &[&str] = &["fs"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    task: String,
}

/// The arguments, or what is wrong with them.
fn parse(args: &str) -> Result<Args, String> {
    let args: Args =
        serde_json::from_str(args).map_err(|e| format!("arguments don't match the schema: {e}"))?;
    if args.task.trim().is_empty() {
        return Err("task is empty: say what the sub-agent should find out".into());
    }
    Ok(args)
}

/// The workspace, from the conversation's first event.
fn workspace() -> Option<String> {
    let first = log_read::read(1, 1).pop()?;
    let body: serde_json::Value = serde_json::from_str(&first.body).ok()?;
    let root = body["workspace"].as_str().filter(|root| *root != "/")?;
    Some(format!("dir:{root}/"))
}

struct ToolAgent;

impl Guest for ToolAgent {
    fn spec() -> ToolSpec {
        ToolSpec {
            name: "agent".into(),
            description: DESCRIPTION.into(),
            parameters: PARAMETERS.into(),
        }
    }

    fn declare(_args: String) -> Claims {
        Claims {
            reads: workspace().into_iter().collect(),
            writes: Vec::new(),
            risk: Risk::ReadOnly,
        }
    }

    fn invoke(args: String, g: &Grant) -> Result<ToolOutput, String> {
        let task = format!("{INSTRUCTIONS}\n\nTask: {}", parse(&args)?.task.trim());
        let tools: Vec<String> = TOOLS.iter().map(|t| t.to_string()).collect();
        Ok(ToolOutput {
            content: sub_agent::run(g, &task, &tools)?,
            retention: Retention::Summarizable,
        })
    }
}

export!(ToolAgent);
