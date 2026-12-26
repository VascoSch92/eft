//! For tests: a tool that runs a sub-agent with the tools that its arguments
//! name, and gives back its answer, or why there is none.
//!
//! Arguments: `{"task": "…", "tools": ["…"]}`. It claims to read the file
//! system, and nothing else.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/tool" });

use harness::api::sub_agent;
use harness::api::types::{Retention, Risk};
use serde::Deserialize;

#[derive(Deserialize)]
struct Args {
    task: String,
    tools: Vec<String>,
}

struct Delegates;

impl Guest for Delegates {
    fn spec() -> ToolSpec {
        ToolSpec {
            name: "delegate".into(),
            description: "Runs a sub-agent.".into(),
            parameters: r#"{"type": "object"}"#.into(),
        }
    }

    fn declare(_args: String) -> Claims {
        Claims {
            reads: vec!["workspace:*".into()],
            writes: Vec::new(),
            risk: Risk::ReadOnly,
        }
    }

    fn invoke(args: String, g: &Grant) -> Result<ToolOutput, String> {
        let args: Args = serde_json::from_str(&args).map_err(|e| e.to_string())?;
        Ok(ToolOutput {
            content: sub_agent::run(g, &args.task, &args.tools)?,
            retention: Retention::Summarizable,
        })
    }
}

export!(Delegates);
