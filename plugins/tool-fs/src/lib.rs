//! File tool: reads or writes one file through the gateway, and claims
//! exactly that file: `file:<path>`.
//!
//! Arguments: `{"op": "read_file", "path": "/abs"}`, or
//! `{"op": "write_file", "path": "/abs", "content": "…", "version": 123}`.
//! `version` is what `read_file` returned; leave it out to create a file.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/tool" });

use harness::api::gateway::{self, GatewayError};
use harness::api::types::{Retention, Risk};
use serde_json::{Value, json};

const PARAMETERS: &str = r#"{
  "type": "object",
  "properties": {
    "op": {"enum": ["read_file", "write_file"]},
    "path": {"type": "string", "description": "An absolute path."},
    "content": {"type": "string", "description": "For write_file: the new contents."},
    "version": {"type": "integer", "description": "For write_file: the version read_file returned. Leave it out to create a file."}
  },
  "required": ["op", "path"]
}"#;

enum Op {
    Read(String),
    Write(String, String, Option<u64>),
}

fn parse(args: &str) -> Option<Op> {
    let v: Value = serde_json::from_str(args).ok()?;
    let path = v.get("path")?.as_str()?.to_string();
    match v.get("op")?.as_str()? {
        "read_file" => Some(Op::Read(path)),
        "write_file" => {
            let content = v.get("content")?.as_str()?.to_string();
            let version = match v.get("version") {
                None | Some(Value::Null) => None,
                Some(n) => Some(n.as_u64()?),
            };
            Some(Op::Write(path, content, version))
        }
        _ => None,
    }
}

fn error(e: GatewayError) -> String {
    match e {
        GatewayError::NotGranted(what) => format!("not granted: {what}"),
        GatewayError::StaleVersion(0) => {
            "the file is gone since it was read; leave `version` out to create it".into()
        }
        GatewayError::StaleVersion(v) => {
            format!("the file changed since it was read; it is now at version {v}")
        }
        GatewayError::SandboxRefused(why) => format!("refused by the sandbox: {why}"),
        GatewayError::Failed(why) => format!("failed: {why}"),
    }
}

struct ToolFs;

impl Guest for ToolFs {
    fn spec() -> ToolSpec {
        ToolSpec {
            name: "fs".into(),
            description: "Read a file, or write one. A write needs the version from the last read."
                .into(),
            parameters: PARAMETERS.into(),
        }
    }

    fn declare(args: String) -> Claims {
        match parse(&args) {
            Some(Op::Read(path)) => Claims {
                reads: vec![format!("file:{path}")],
                writes: vec![],
                risk: Risk::ReadOnly,
            },
            Some(Op::Write(path, ..)) => Claims {
                reads: vec![],
                writes: vec![format!("file:{path}")],
                risk: Risk::Reversible,
            },
            // Arguments it can't read: claim everything, so the call runs
            // alone and its grant covers nothing (P1).
            None => Claims {
                reads: vec![],
                writes: vec!["*".into()],
                risk: Risk::Destructive,
            },
        }
    }

    fn invoke(args: String, g: &Grant) -> Result<ToolOutput, String> {
        match parse(&args).ok_or("arguments don't match the schema")? {
            Op::Read(path) => {
                let (data, version) = gateway::read_file(g, &path).map_err(error)?;
                let content = String::from_utf8_lossy(&data);
                Ok(ToolOutput {
                    content: json!({"version": version, "content": content}).to_string(),
                    retention: Retention::Refetchable,
                })
            }
            Op::Write(path, content, version) => {
                let v =
                    gateway::write_file(g, &path, content.as_bytes(), version).map_err(error)?;
                Ok(ToolOutput {
                    content: json!({"version": v}).to_string(),
                    retention: Retention::Summarizable,
                })
            }
        }
    }
}

export!(ToolFs);
