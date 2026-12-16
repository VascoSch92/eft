//! Shell tool: runs one command with `sh -c` through the gateway. The
//! sandbox can't confine a command to narrower claims, so every call claims
//! to write `workspace:*`, and the policy asks first (docs/14).
//!
//! Arguments: `{"command": "…", "cwd": "/abs", "secrets": {"VAR": "name"}}`.
//! `secrets` is optional: it sets each variable to the named secret, whose
//! value the tool never sees. The call claims to read `secret:<name>` for
//! each one, which the gateway checks.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/tool" });

use harness::api::gateway::{self, GatewayError};
use harness::api::types::{Retention, Risk};
use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::json;

const PARAMETERS: &str = r#"{
  "type": "object",
  "properties": {
    "command": {"type": "string"},
    "cwd": {"type": "string", "description": "An absolute path."},
    "secrets": {
      "type": "object",
      "description": "Environment variables to set, each to the secret of the given name.",
      "additionalProperties": {"type": "string"}
    }
  },
  "required": ["command", "cwd"]
}"#;

#[derive(Deserialize)]
struct Command {
    command: String,
    cwd: String,
    /// Left out or `null`: none.
    secrets: Option<BTreeMap<String, String>>,
}

/// The arguments, or serde's message naming what is wrong with them.
fn parse(args: &str) -> Result<Command, String> {
    serde_json::from_str(args).map_err(|e| format!("arguments don't match the schema: {e}"))
}

fn error(e: GatewayError) -> String {
    match e {
        GatewayError::NotGranted(what) => format!("not granted: {what}"),
        GatewayError::StaleVersion(v) => format!("stale version {v}"),
        GatewayError::SandboxRefused(why) => format!("refused by the sandbox: {why}"),
        GatewayError::Failed(why) => format!("failed: {why}"),
    }
}

struct ToolShell;

impl Guest for ToolShell {
    fn spec() -> ToolSpec {
        ToolSpec {
            name: "shell".into(),
            description: "Run a shell command in a directory. Every command asks for approval."
                .into(),
            parameters: PARAMETERS.into(),
        }
    }

    fn declare(args: String) -> Claims {
        let secrets = parse(&args).ok().and_then(|c| c.secrets);
        Claims {
            reads: secrets
                .iter()
                .flatten()
                .map(|(_, name)| format!("secret:{name}"))
                .collect(),
            writes: vec!["workspace:*".into()],
            risk: Risk::Destructive,
        }
    }

    fn invoke(args: String, g: &Grant) -> Result<ToolOutput, String> {
        let c = parse(&args)?;
        let argv = ["sh", "-c", &c.command].map(String::from);
        let secrets: Vec<_> = c.secrets.into_iter().flatten().collect();
        let r = gateway::exec(g, &argv, &c.cwd, &[], &secrets).map_err(error)?;
        let out = json!({
            "exit_code": r.exit_code,
            "stdout": String::from_utf8_lossy(&r.stdout),
            "stderr": String::from_utf8_lossy(&r.stderr),
        });
        Ok(ToolOutput {
            content: out.to_string(),
            retention: Retention::Summarizable,
        })
    }
}

export!(ToolShell);
