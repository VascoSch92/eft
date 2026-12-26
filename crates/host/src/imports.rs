//! What a plugin imports: the state of one call, the host side of
//! `log-read` and `gateway`, and the conversions between their WIT types
//! and the native ones.

use std::sync::Arc;

use event_log::{BlobStore, Content, LogStore};
use gateway::{Gateway, GatewayError, Live};
use types::{Claims, ConversationId, Digest, Risk, Seq};
use wasmtime::component::{Resource, ResourceTable};

use crate::bindings::tool::harness::api::gateway as wit_gateway;
use crate::bindings::tool::harness::api::{
    log_read, plugin_types, settings, side_model, sub_agent, types as wit, wire_types,
};
use crate::{
    Clock, Examples, Grant, HttpRequest, HttpResponse, Index, Making, Memory, SideModel,
    ToolSettings, Training,
};

/// The state of one call: what its `log-read` import may see, for `invoke`
/// where its `gateway` import goes, and what it has used.
pub struct Ctx {
    pub(crate) log: Arc<dyn LogStore + Send + Sync>,
    pub(crate) blobs: Arc<dyn BlobStore + Send + Sync>,
    /// The conversation it reads, and the last seq it may see. `None` for a
    /// call with no conversation, which can't read.
    pub(crate) reads: Option<(ConversationId, Seq)>,
    /// The gateway, and the turn that says whether the grant is live.
    pub(crate) effects: Option<(Arc<Gateway>, Arc<dyn Live>)>,
    /// What answers a tool's questions to the model and runs its sub-agents,
    /// for `invoke`.
    pub(crate) side_model: Option<Arc<dyn SideModel>>,
    /// What a tool may read of `eft.toml`.
    pub(crate) settings: ToolSettings,
    /// What answers the imports of a training plugin.
    pub(crate) training: Option<Arc<dyn Training>>,
    /// The same for a plugin that makes artifacts.
    pub(crate) making: Option<Arc<dyn Making>>,
    /// The same for one that chooses among them.
    pub(crate) index: Option<Arc<dyn Index>>,
    /// The same for a search that asks for examples.
    pub(crate) examples: Option<Arc<dyn Examples>>,
    pub(crate) memory: Memory,
    pub(crate) clock: Clock,
    pub(crate) table: ResourceTable,
}

impl Ctx {
    fn reads(&self) -> wasmtime::Result<(&ConversationId, Seq)> {
        match &self.reads {
            Some((c, upto)) => Ok((c, *upto)),
            None => wasmtime::bail!("this call reads no conversation"),
        }
    }

    /// The gateway, the turn and the grant for one effect, or `None`
    /// outside `invoke`.
    fn effect(
        &self,
        g: &Resource<Grant>,
    ) -> wasmtime::Result<Option<(&Gateway, &dyn Live, &Grant)>> {
        let Some((gateway, live)) = &self.effects else {
            return Ok(None);
        };
        Ok(Some((gateway, &**live, self.table.get(g)?)))
    }
}

pub(crate) fn to_wit(c: &Claims) -> wit::Claims {
    wit::Claims {
        reads: c.reads.clone(),
        writes: c.writes.clone(),
        risk: match c.risk {
            Risk::ReadOnly => wit::Risk::ReadOnly,
            Risk::Reversible => wit::Risk::Reversible,
            Risk::Destructive => wit::Risk::Destructive,
        },
    }
}

pub(crate) fn from_wit(c: wit::Claims) -> Claims {
    Claims {
        reads: c.reads,
        writes: c.writes,
        risk: match c.risk {
            wit::Risk::ReadOnly => Risk::ReadOnly,
            wit::Risk::Reversible => Risk::Reversible,
            wit::Risk::Destructive => Risk::Destructive,
        },
    }
}

impl From<HttpRequest> for gateway::HttpRequest {
    fn from(r: HttpRequest) -> Self {
        gateway::HttpRequest {
            method: r.method,
            url: r.url,
            headers: r.headers,
            body: r.body,
        }
    }
}

impl From<gateway::HttpRequest> for HttpRequest {
    fn from(r: gateway::HttpRequest) -> Self {
        HttpRequest {
            method: r.method,
            url: r.url,
            headers: r.headers,
            body: r.body,
        }
    }
}

impl From<HttpResponse> for gateway::HttpResponse {
    fn from(r: HttpResponse) -> Self {
        gateway::HttpResponse {
            status: r.status,
            headers: r.headers,
            body: r.body,
        }
    }
}

impl From<gateway::HttpResponse> for HttpResponse {
    fn from(r: gateway::HttpResponse) -> Self {
        HttpResponse {
            status: r.status,
            headers: r.headers,
            body: r.body,
        }
    }
}

impl wit::Host for Ctx {}

impl wit::HostGrant for Ctx {
    fn drop(&mut self, g: Resource<Grant>) -> wasmtime::Result<()> {
        self.table.delete(g)?;
        Ok(())
    }
}

impl wire_types::Host for Ctx {}

impl plugin_types::Host for Ctx {}

impl log_read::Host for Ctx {
    fn head(&mut self) -> wasmtime::Result<Seq> {
        let (c, upto) = self.reads()?;
        let head = self.log.head(c).map_err(|e| wasmtime::format_err!("{e}"))?;
        Ok(head.min(upto))
    }

    fn read(&mut self, start: Seq, limit: u32) -> wasmtime::Result<Vec<wit::Event>> {
        let (c, upto) = self.reads()?;
        if start > upto {
            return Ok(Vec::new());
        }
        // Ask the store for nothing past `upto`, so the host doesn't load it.
        let limit = (upto - start).saturating_add(1).min(u64::from(limit)) as u32;
        let events = self
            .log
            .read(c, start, limit)
            .map_err(|e| wasmtime::format_err!("{e}"))?;
        events
            .into_iter()
            .map(|e| {
                Ok(wit::Event {
                    seq: e.seq,
                    at_ms: e.ts.as_ms(),
                    kind: e.kind().into(),
                    body: e.body.to_json()?.to_string(),
                    call: e.call.map(|c| c.0),
                })
            })
            .collect()
    }

    /// Blobs are named by their content, so reading one keeps a call a
    /// function of the log.
    fn blob(&mut self, digest: String, max_bytes: u32) -> wasmtime::Result<Option<String>> {
        self.blob_range(digest, 0, max_bytes)
    }

    fn blob_range(
        &mut self,
        digest: String,
        start: u64,
        max_bytes: u32,
    ) -> wasmtime::Result<Option<String>> {
        self.reads()?;
        let content = self
            .blobs
            .get_range(&Digest(digest), start, max_bytes as usize);
        let bytes = match content {
            Ok(Content::Present(bytes)) => bytes,
            Ok(Content::Redacted { .. } | Content::Missing) => return Ok(None),
            Err(event_log::Error::InvalidDigest(_)) => return Ok(None),
            Err(e) => wasmtime::bail!("{e}"),
        };
        // A character the cut split in two is left out, not shown as U+FFFD:
        // the bytes of one that `start` split, and of one at the end.
        let lead = match start {
            0 => 0,
            _ => bytes
                .iter()
                .take(3)
                .take_while(|b| (0x80..0xc0).contains(*b))
                .count(),
        };
        let bytes = &bytes[lead..];
        let bytes = match std::str::from_utf8(bytes) {
            Err(e) if e.error_len().is_none() => &bytes[..e.valid_up_to()],
            _ => bytes,
        };
        let mut text = String::from_utf8_lossy(bytes).into_owned();
        let mut end = text.len().min(max_bytes as usize);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        Ok(Some(text))
    }
}

/// Every effect goes to the gateway, which checks the grant.
impl wit_gateway::Host for Ctx {
    fn read_file(
        &mut self,
        g: Resource<Grant>,
        path: String,
    ) -> wasmtime::Result<Result<(Vec<u8>, u64), wit_gateway::GatewayError>> {
        let Some((gateway, live, grant)) = self.effect(&g)? else {
            return Ok(Err(outside_invoke()));
        };
        Ok(gateway.read_file(live, grant, &path).map_err(wit_error))
    }

    fn write_file(
        &mut self,
        g: Resource<Grant>,
        path: String,
        data: Vec<u8>,
        read_version: Option<u64>,
    ) -> wasmtime::Result<Result<u64, wit_gateway::GatewayError>> {
        let Some((gateway, live, grant)) = self.effect(&g)? else {
            return Ok(Err(outside_invoke()));
        };
        let written = gateway.write_file(live, grant, &path, &data, read_version);
        Ok(written.map_err(wit_error))
    }

    fn list_dir(
        &mut self,
        g: Resource<Grant>,
        path: String,
        limit: u32,
    ) -> wasmtime::Result<Result<wit_gateway::DirListing, wit_gateway::GatewayError>> {
        let Some((gateway, live, grant)) = self.effect(&g)? else {
            return Ok(Err(outside_invoke()));
        };
        let entry = |e: gateway::DirEntry| wit_gateway::DirEntry {
            name: e.name,
            kind: match e.kind {
                gateway::EntryKind::File => wit_gateway::EntryKind::File,
                gateway::EntryKind::Dir => wit_gateway::EntryKind::Dir,
                gateway::EntryKind::Symlink => wit_gateway::EntryKind::Symlink,
                gateway::EntryKind::Other => wit_gateway::EntryKind::Other,
            },
        };
        Ok(gateway
            .list_dir(live, grant, &path, limit)
            .map(|l| wit_gateway::DirListing {
                entries: l.entries.into_iter().map(entry).collect(),
                more: l.more,
                hidden: l.hidden,
            })
            .map_err(wit_error))
    }

    fn search_text(
        &mut self,
        g: Resource<Grant>,
        path: String,
        text: String,
        limit: u32,
    ) -> wasmtime::Result<Result<wit_gateway::TextMatches, wit_gateway::GatewayError>> {
        let Some((gateway, live, grant)) = self.effect(&g)? else {
            return Ok(Err(outside_invoke()));
        };
        let line = |m: gateway::Match| wit_gateway::TextMatch {
            path: m.path,
            line: m.line,
            text: m.text,
        };
        Ok(gateway
            .search_text(live, grant, &path, &text, limit)
            .map(|m| wit_gateway::TextMatches {
                matches: m.matches.into_iter().map(line).collect(),
                cut: m.cut,
                hidden: m.hidden,
            })
            .map_err(wit_error))
    }

    fn exec(
        &mut self,
        g: Resource<Grant>,
        argv: Vec<String>,
        cwd: String,
        stdin: Vec<u8>,
        secrets: Vec<(String, String)>,
    ) -> wasmtime::Result<Result<wit_gateway::ExecReport, wit_gateway::GatewayError>> {
        let Some((gateway, live, grant)) = self.effect(&g)? else {
            return Ok(Err(outside_invoke()));
        };
        let cmd = gateway::Command {
            argv,
            cwd,
            stdin,
            secrets,
        };
        Ok(gateway
            .exec(live, grant, &cmd)
            .map(|r| wit_gateway::ExecReport {
                exit_code: r.exit_code,
                stdout: r.stdout,
                stderr: r.stderr,
            })
            .map_err(wit_error))
    }

    fn fetch(
        &mut self,
        g: Resource<Grant>,
        req: HttpRequest,
    ) -> wasmtime::Result<Result<HttpResponse, wit_gateway::GatewayError>> {
        let Some((gateway, live, grant)) = self.effect(&g)? else {
            return Ok(Err(outside_invoke()));
        };
        Ok(gateway
            .fetch(live, grant, req.into())
            .map(Into::into)
            .map_err(wit_error))
    }

    fn fetch_with_secrets(
        &mut self,
        g: Resource<Grant>,
        req: HttpRequest,
        secrets: Vec<wit_gateway::SecretHeader>,
    ) -> wasmtime::Result<Result<HttpResponse, wit_gateway::GatewayError>> {
        let Some((gateway, live, grant)) = self.effect(&g)? else {
            return Ok(Err(outside_invoke()));
        };
        let secrets: Vec<_> = secrets
            .into_iter()
            .map(|h| gateway::SecretHeader {
                secret: h.secret,
                header: h.name,
                prefix: h.prefix,
            })
            .collect();
        Ok(gateway
            .fetch_with_secrets(live, grant, req.into(), &secrets)
            .map(Into::into)
            .map_err(wit_error))
    }
}

impl settings::Host for Ctx {
    fn get(&mut self, name: String) -> wasmtime::Result<Option<String>> {
        Ok(self.settings.get(&name).cloned())
    }
}

impl side_model::Host for Ctx {
    fn ask(
        &mut self,
        g: Resource<Grant>,
        instructions: String,
        text: String,
    ) -> wasmtime::Result<Result<String, String>> {
        let Some(model) = &self.side_model else {
            return Ok(Err("no grant outside invoke".into()));
        };
        Ok(model.ask(self.table.get(&g)?, &instructions, &text))
    }
}

impl sub_agent::Host for Ctx {
    fn run(
        &mut self,
        g: Resource<Grant>,
        task: String,
        tools: Vec<String>,
    ) -> wasmtime::Result<Result<String, String>> {
        let Some(model) = &self.side_model else {
            return Ok(Err("no grant outside invoke".into()));
        };
        Ok(model.run_agent(self.table.get(&g)?, &task, &tools))
    }
}

fn outside_invoke() -> wit_gateway::GatewayError {
    wit_gateway::GatewayError::NotGranted("no grant outside invoke".into())
}

fn wit_error(e: GatewayError) -> wit_gateway::GatewayError {
    match e {
        GatewayError::NotGranted(what) => wit_gateway::GatewayError::NotGranted(what),
        GatewayError::StaleVersion(v) => wit_gateway::GatewayError::StaleVersion(v),
        GatewayError::SandboxRefused(why) => wit_gateway::GatewayError::SandboxRefused(why),
        GatewayError::NoResponse(why) | GatewayError::BrokeOff(why) | GatewayError::Failed(why) => {
            wit_gateway::GatewayError::Failed(why)
        }
    }
}
