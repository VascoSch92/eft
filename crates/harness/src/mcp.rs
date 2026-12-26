//! Trying an MCP server, outside a conversation.

use std::path::Path;
use std::sync::{Arc, Mutex};

use gateway::{Gateway, Secrets, UnconfinedBackend};
use host::SideModel;
use kernel::{GateSettings, Grant, Proposal, Turn};
use types::{BlobRef, CallId, ConversationId};
use versions::MCP_TOOL;

use crate::Harness;
use crate::harness::BASE;

/// No model is there for the tool to ask, and it asks none.
struct NoModel;

impl SideModel for NoModel {
    fn ask(&self, _: &Grant, _: &str, _: &str) -> Result<String, String> {
        Err("there is no model here".into())
    }
}

/// The tools of the MCP server `name` of the agent at `source`, as the agent
/// sees them, or why it would see none: asked now, by the agent's own
/// plugin. You asked for it, so no policy votes on it.
pub fn mcp_tools(source: &Path, secrets: Arc<dyn Secrets>, name: &str) -> Result<String, String> {
    let text = |e: &dyn std::fmt::Display| e.to_string();
    let harness = Harness::load(source, None, secrets.clone()).map_err(|e| text(&e))?;
    let tools = &harness.shared.plugins.tools;
    let tool = tools.iter().find(|t| t.name == MCP_TOOL);
    let tool = &tool.ok_or("the agent has no MCP tool")?.plugin;
    let args = serde_json::json!({"server": name, "action": "list"}).to_string();
    let c = ConversationId("mcp".into());
    let claims = tool.declare(&c, &args).map_err(|e| text(&e))?;
    let gate = GateSettings {
        base: BASE,
        ask_ms: 0,
    };
    let turn = Arc::new(Mutex::new(Turn::new(c.clone(), 1, gate, 0)));
    let proposal = Proposal {
        call: CallId("1.mcp".into()),
        tool: "mcp".into(),
        args: BlobRef {
            blob: event_log::line_digest(args.as_bytes()),
            size: args.len() as u64,
        },
        claims: Some(claims),
    };
    let grant = crate::trainer::grant(&turn, proposal)?;
    let gateway = Gateway::new(Box::new(UnconfinedBackend), Box::new(secrets));
    let gateway = Arc::new(gateway.map_err(|e| text(&e))?);
    let out = tool.invoke(&c, &args, &gateway, turn, Arc::new(NoModel), grant);
    Ok(out.map_err(|e| text(&e))??.content)
}
