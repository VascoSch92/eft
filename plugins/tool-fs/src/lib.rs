//! File tool: reads or writes one file through the gateway, and claims
//! exactly that file: `file:<path>`.
//!
//! Arguments: `{"op": "read_file", "path": "/abs"}`, or
//! `{"op": "write_file", "path": "/abs", "content": "…", "version": 123}`.
//! `version` is what `read_file` returned; leave it out to create a file.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/tool" });

use harness::api::gateway::{self, GatewayError};
use harness::api::types::{Retention, Risk};
use serde::Deserialize;
use serde_json::json;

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

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Op {
    ReadFile {
        path: String,
    },
    WriteFile {
        path: String,
        content: String,
        version: Option<u64>,
    },
}

/// The arguments, or serde's message naming what is wrong with them.
fn parse(args: &str) -> Result<Op, String> {
    serde_json::from_str(args).map_err(|e| format!("arguments don't match the schema: {e}"))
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
            Ok(Op::ReadFile { path }) => Claims {
                reads: vec![format!("file:{path}")],
                writes: vec![],
                risk: Risk::ReadOnly,
            },
            Ok(Op::WriteFile { path, .. }) => Claims {
                reads: vec![],
                writes: vec![format!("file:{path}")],
                risk: Risk::Reversible,
            },
            // Arguments it can't read: claim everything, so the call runs
            // alone and its grant covers nothing (P1).
            Err(_) => Claims {
                reads: vec![],
                writes: vec!["*".into()],
                risk: Risk::Destructive,
            },
        }
    }

    fn invoke(args: String, g: &Grant) -> Result<ToolOutput, String> {
        match parse(&args)? {
            Op::ReadFile { path } => {
                let (data, version) = gateway::read_file(g, &path).map_err(error)?;
                let content = String::from_utf8_lossy(&data);
                Ok(ToolOutput {
                    content: json!({"version": version, "content": content}).to_string(),
                    retention: Retention::Refetchable,
                })
            }
            Op::WriteFile {
                path,
                content,
                version,
            } => {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_arguments_get_serdes_message() {
        for (args, problem) in [
            (
                r#"{"op":"delete","path":"/w/a"}"#,
                "unknown variant `delete`",
            ),
            (r#"{"op":"read_file"}"#, "missing field `path`"),
            (
                r#"{"op":"write_file","path":"/w/a","content":"x","version":"7"}"#,
                "invalid type: string \"7\", expected u64",
            ),
            ("not json", "expected ident"),
        ] {
            let e = parse(args).err().expect(args);
            assert!(e.starts_with("arguments don't match the schema: "), "{e}");
            assert!(e.contains(problem), "{args}: {e}");
        }
        assert!(matches!(
            parse(r#"{"op":"read_file","path":"/w/a"}"#),
            Ok(Op::ReadFile { path }) if path == "/w/a"
        ));
    }
}
