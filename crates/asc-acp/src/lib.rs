//! Dual-stack ACP stdio protocol adapter supporting:
//! - **ACP v1 (Latest stable)** (`protocolVersion: 1`, `schema-v1.27.0` baseline)
//! - **ACP v2 (Preview)** (`protocolVersion: 2`, aligned with Nov 2026 v2 spec:
//!   role-agnostic `info`/`capabilities`, object support markers `{}`, explicit
//!   `session.mcp.stdio`, immediate `session/prompt` insertion ack `{messageId}`
//!   + `state_update` foreground lifecycle, `session/resume` with `replayFrom`
//!   + `replay_complete`, strict `-32002`/`-32022`/`-32600`/`-32601`/`-32602` errors).
//!
//! Stdout is strictly protocol-owned JSON-RPC 2.0 lines; diagnostics go to stderr.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, Write};
use std::path::Path;

use asc_core::controller::SessionController;
use asc_core::errors::ControlError;
use asc_core::models::{ControlEvent, RunState};
use asc_core::{PACKAGE_NAME, VERSION};
use serde_json::{json, Map, Value};
use uuid::Uuid;

/// Latest stable ACP wire major version.
pub const ACP_WIRE_MAJOR: u32 = 1;
/// Preview ACP wire major version supported side-by-side via `initialize` negotiation.
pub const ACP_PREVIEW_MAJOR: u32 = 2;
/// Pinned released ACP v1 schema baseline.
pub const ACP_SCHEMA_BASELINE: &str = "schema-v1.27.0";
/// Supported negotiated protocol versions in ascending order.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[u64] = &[1, 2];

pub const MCP_BASELINE_URL: &str =
    "https://agentclientprotocol.com/protocol/v1/session-setup#mcp-servers";

// JSON-RPC 2.0 & ACP standard error codes
pub const ERR_INVALID_REQUEST: i64 = -32600;
pub const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub const ERR_INVALID_PARAMS: i64 = -32602;
pub const ERR_INTERNAL: i64 = -32603;
pub const ERR_SESSION_NOT_FOUND: i64 = -32002;
pub const ERR_UNSUPPORTED_VERSION: i64 = -32022;

#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("code".into(), json!(self.code));
        obj.insert("message".into(), Value::String(self.message.clone()));
        if let Some(ref data) = self.data {
            obj.insert("data".into(), data.clone());
        }
        Value::Object(obj)
    }
}

/// Enforce the ACP v1 stdio MCP baseline before opening stdio for a runtime.
///
/// Profiles that cannot honor per-session stdio MCP (`cursor`, `pi`, `antigravity`)
/// are refused before any protocol bytes reach stdout.
pub fn require_stdio_mcp_baseline(
    controller: &dyn SessionController,
    runtime: &str,
) -> Result<(), ControlError> {
    let caps = controller.capabilities(runtime).map_err(|exc| {
        ControlError::unsupported(format!(
            "Runtime {runtime:?} cannot be served over ACP: the stdio MCP baseline could not be verified (backend probe refused: {}). {MCP_BASELINE_URL}",
            exc.code
        ))
        .with_hint("Serve a baseline-conformant runtime (claude, codex, opencode) instead.")
    })?;
    let supported = caps
        .get("mcp_configuration")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || caps.get("mcp").and_then(Value::as_str) == Some("supported");
    if !supported {
        return Err(ControlError::unsupported(format!(
            "Runtime {runtime:?} cannot be served over ACP: stable v1 requires stdio MCP support, but this runtime/controller reports no stdio MCP baseline. {MCP_BASELINE_URL}"
        ))
        .with_hint(
            "Serve a baseline-conformant runtime (claude, codex, opencode) instead; direct SDK/CLI control is unaffected.",
        ));
    }
    Ok(())
}

fn control_err_to_rpc(err: &ControlError, session_id: Option<&str>) -> RpcError {
    let (code, data) = match err.code.as_str() {
        "usage_error" | "unsupported" | "model_selection_unsupported" => {
            (ERR_INVALID_PARAMS, json!({"code": err.code}))
        }
        "not_found" => {
            let mut d = Map::new();
            d.insert("code".into(), Value::String(err.code.clone()));
            if let Some(sid) = session_id {
                d.insert("sessionId".into(), Value::String(sid.to_string()));
            }
            (ERR_SESSION_NOT_FOUND, Value::Object(d))
        }
        _ => (ERR_INTERNAL, json!({"code": err.code})),
    };
    RpcError::new(code, err.message.clone()).with_data(data)
}

/// Normalize ACP `mcpServers` entries into neutral `asc-core` stdio server objects.
///
/// Supports both v1 (`type` omitted, `env` as `[{name, value}]`) and v2
/// (`type: "stdio"`, `args`/`env` optional). Rejects duplicates, relative
/// commands, and unsupported transports with `-32602`.
fn normalize_acp_mcp_servers(raw: Option<&Value>, version: u64) -> Result<Vec<Value>, RpcError> {
    let Some(val) = raw else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let arr = val
        .as_array()
        .ok_or_else(|| RpcError::new(ERR_INVALID_PARAMS, "mcpServers must be an array"))?;

    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let obj = entry.as_object().ok_or_else(|| {
            RpcError::new(
                ERR_INVALID_PARAMS,
                "Each mcpServers entry must be an object",
            )
        })?;
        let transport = obj.get("type").and_then(Value::as_str);
        if version >= 2 && transport.is_none() {
            return Err(RpcError::new(
                ERR_INVALID_PARAMS,
                "ACP v2 requires an explicit 'type' discriminator on every mcpServers entry",
            ));
        }
        if let Some(t) = transport {
            if t != "stdio" {
                return Err(RpcError::new(
                    ERR_INVALID_PARAMS,
                    format!("Unsupported MCP transport {t:?}; only 'stdio' is supported"),
                ));
            }
        }
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                RpcError::new(ERR_INVALID_PARAMS, "MCP server requires a nonempty name")
            })?;
        if !seen.insert(name.to_string()) {
            return Err(RpcError::new(
                ERR_INVALID_PARAMS,
                format!("Duplicate MCP server name: {name:?}"),
            ));
        }
        let command = obj
            .get("command")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                RpcError::new(ERR_INVALID_PARAMS, "MCP server requires a nonempty command")
            })?;
        if !Path::new(command).is_absolute() {
            return Err(RpcError::new(
                ERR_INVALID_PARAMS,
                format!("MCP stdio command must be an absolute path: {command:?}"),
            ));
        }
        let args: Vec<Value> = match obj.get("args") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(a)) => a.clone(),
            _ => {
                return Err(RpcError::new(
                    ERR_INVALID_PARAMS,
                    "MCP server args must be an array of strings",
                ))
            }
        };
        let mut env_map = Map::new();
        if let Some(raw_env) = obj.get("env") {
            match raw_env {
                Value::Null => {}
                Value::Array(items) => {
                    for item in items {
                        let eobj = item.as_object().ok_or_else(|| {
                            RpcError::new(
                                ERR_INVALID_PARAMS,
                                "MCP env entries must be {name, value} objects",
                            )
                        })?;
                        let k = eobj.get("name").and_then(Value::as_str).ok_or_else(|| {
                            RpcError::new(ERR_INVALID_PARAMS, "MCP env entry requires 'name'")
                        })?;
                        let v = eobj.get("value").and_then(Value::as_str).ok_or_else(|| {
                            RpcError::new(ERR_INVALID_PARAMS, "MCP env entry requires 'value'")
                        })?;
                        env_map.insert(k.to_string(), Value::String(v.to_string()));
                    }
                }
                Value::Object(map) => {
                    for (k, v) in map {
                        let s = v.as_str().ok_or_else(|| {
                            RpcError::new(ERR_INVALID_PARAMS, "MCP env values must be strings")
                        })?;
                        env_map.insert(k.clone(), Value::String(s.to_string()));
                    }
                }
                _ => {
                    return Err(RpcError::new(
                        ERR_INVALID_PARAMS,
                        "MCP env must be an array of {name, value} entries",
                    ))
                }
            }
        }
        out.push(json!({
            "type": "stdio",
            "name": name,
            "command": command,
            "args": args,
            "env": env_map,
        }));
    }
    Ok(out)
}

fn validate_prompt_blocks(raw: Option<&Value>) -> Result<Vec<Value>, RpcError> {
    let arr = raw
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| {
            RpcError::new(
                ERR_INVALID_PARAMS,
                "prompt must be a nonempty array of content blocks",
            )
        })?;
    let mut blocks = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item.as_object().ok_or_else(|| {
            RpcError::new(
                ERR_INVALID_PARAMS,
                "Each prompt content block must be an object",
            )
        })?;
        match obj.get("type").and_then(Value::as_str) {
            Some("text") => {
                let text = obj.get("text").and_then(Value::as_str).ok_or_else(|| {
                    RpcError::new(ERR_INVALID_PARAMS, "text block requires string 'text'")
                })?;
                blocks.push(json!({"type": "text", "text": text}));
            }
            Some("resource_link") => {
                let uri = obj
                    .get("uri")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        RpcError::new(
                            ERR_INVALID_PARAMS,
                            "resource_link block requires nonempty 'uri'",
                        )
                    })?;
                let mut link = Map::new();
                link.insert("type".into(), Value::String("resource_link".into()));
                link.insert("uri".into(), Value::String(uri.to_string()));
                if let Some(title) = obj
                    .get("title")
                    .or_else(|| obj.get("name"))
                    .and_then(Value::as_str)
                {
                    link.insert("title".into(), Value::String(title.to_string()));
                }
                if let Some(mime) = obj.get("mimeType").and_then(Value::as_str) {
                    link.insert("mimeType".into(), Value::String(mime.to_string()));
                }
                blocks.push(Value::Object(link));
            }
            other => {
                return Err(RpcError::new(
                    ERR_INVALID_PARAMS,
                    format!(
                        "Unsupported prompt content block type {other:?}; only baseline 'text' and 'resource_link' are advertised"
                    ),
                ));
            }
        }
    }
    Ok(blocks)
}

/// Dual-stack ACP v1/v2 agent over a shared `SessionController`.
pub struct ControlAgent<'a> {
    controller: &'a dyn SessionController,
    runtime: String,
    actor: String,
    negotiated_version: Option<u64>,
    saw_non_init_request: bool,
    active_runs: HashMap<String, String>,
    v2_idempotency: HashMap<(String, String), String>,
}

impl<'a> ControlAgent<'a> {
    pub fn new(
        controller: &'a dyn SessionController,
        runtime: impl Into<String>,
        actor: impl Into<String>,
    ) -> Self {
        Self {
            controller,
            runtime: runtime.into(),
            actor: actor.into(),
            negotiated_version: None,
            saw_non_init_request: false,
            active_runs: HashMap::new(),
            v2_idempotency: HashMap::new(),
        }
    }

    pub fn negotiated_version(&self) -> Option<u64> {
        self.negotiated_version
    }

    fn runtime_supports_stdio_mcp(&self) -> bool {
        self.controller
            .capabilities(&self.runtime)
            .ok()
            .and_then(|c| c.get("mcp_configuration").and_then(Value::as_bool))
            .unwrap_or(false)
    }

    /// Process one incoming JSON-RPC message and return outgoing notifications + optional response.
    pub fn handle_message(&mut self, msg: &Value) -> (Vec<Value>, Option<Value>) {
        // ACP forbids JSON-RPC batch arrays.
        if msg.is_array() {
            return (
                Vec::new(),
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": RpcError::new(ERR_INVALID_REQUEST, "JSON-RPC batches are not supported by ACP").to_json(),
                })),
            );
        }
        let Some(obj) = msg.as_object() else {
            return (
                Vec::new(),
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": RpcError::new(ERR_INVALID_REQUEST, "JSON-RPC message must be an object").to_json(),
                })),
            );
        };
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return (Vec::new(), None);
        };

        // ACP v2 forbids requests carrying explicit `id: null`.
        let has_id = obj.contains_key("id");
        let id = obj.get("id").cloned();
        if has_id && matches!(id, Some(Value::Null)) {
            return (
                Vec::new(),
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": RpcError::new(ERR_INVALID_REQUEST, "Request id must not be null").to_json(),
                })),
            );
        }

        let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));
        let mut notifications = Vec::new();
        let outcome = self.dispatch(method, &params, &mut notifications);

        let response = id.map(|req_id| match outcome {
            Ok(result) => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": result,
            }),
            Err(err) => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": err.to_json(),
            }),
        });
        (notifications, response)
    }

    fn dispatch(
        &mut self,
        method: &str,
        params: &Value,
        notifications: &mut Vec<Value>,
    ) -> Result<Value, RpcError> {
        if method == "initialize" {
            if self.saw_non_init_request {
                return Err(RpcError::new(
                    ERR_INVALID_REQUEST,
                    "initialize cannot be called again after other requests",
                ));
            }
            return self.handle_initialize(params);
        }

        let Some(version) = self.negotiated_version else {
            return Err(RpcError::new(
                ERR_INVALID_REQUEST,
                "Connection is not initialized; call initialize first",
            ));
        };
        self.saw_non_init_request = true;

        match method {
            "session/new" => self.handle_session_new(params, version),
            "session/list" => self.handle_session_list(params),
            "session/load" => {
                if version >= 2 {
                    return Err(RpcError::new(
                        ERR_METHOD_NOT_FOUND,
                        "session/load was removed in ACP v2; use session/resume with replayFrom",
                    ));
                }
                self.handle_session_load(params, notifications)
            }
            "session/resume" => self.handle_session_resume(params, version, notifications),
            "session/close" => self.handle_session_close(params, version, notifications),
            "session/prompt" => self.handle_session_prompt(params, version, notifications),
            "session/cancel" => {
                self.handle_session_cancel(params, version, notifications)?;
                Ok(json!({}))
            }
            "$/cancel_request" => Ok(json!({})),
            _ => Err(RpcError::new(
                ERR_METHOD_NOT_FOUND,
                format!("Method not implemented: {method}"),
            )),
        }
    }

    fn handle_initialize(&mut self, params: &Value) -> Result<Value, RpcError> {
        let requested = params
            .get("protocolVersion")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                RpcError::new(
                    ERR_INVALID_PARAMS,
                    "initialize requires an integer protocolVersion",
                )
            })?;
        let selected = SUPPORTED_PROTOCOL_VERSIONS
            .iter()
            .copied()
            .filter(|&v| v <= requested)
            .max();
        let Some(version) = selected else {
            return Err(RpcError::new(
                ERR_UNSUPPORTED_VERSION,
                format!("Unsupported protocol version: {requested}"),
            )
            .with_data(json!({
                "requested": requested,
                "supported": SUPPORTED_PROTOCOL_VERSIONS,
            })));
        };
        self.negotiated_version = Some(version);

        if version == 1 {
            Ok(json!({
                "protocolVersion": 1,
                "agentInfo": {
                    "name": PACKAGE_NAME,
                    "version": VERSION,
                },
                "agentCapabilities": {
                    "loadSession": true,
                    "promptCapabilities": {
                        "image": false,
                        "audio": false,
                        "embeddedContext": false,
                    },
                    "mcpCapabilities": {
                        "http": false,
                        "sse": false,
                    },
                    "sessionCapabilities": {
                        "list": {},
                        "resume": {},
                        "close": {},
                    },
                },
                "authMethods": [],
            }))
        } else {
            let mut mcp_caps = Map::new();
            if self.runtime_supports_stdio_mcp() {
                mcp_caps.insert("stdio".into(), json!({}));
            }
            Ok(json!({
                "protocolVersion": 2,
                "info": {
                    "name": PACKAGE_NAME,
                    "title": "Agent Session Control",
                    "version": VERSION,
                },
                "capabilities": {
                    "session": {
                        "prompt": {},
                        "mcp": Value::Object(mcp_caps),
                    },
                },
                "authMethods": [],
            }))
        }
    }

    fn handle_session_new(&mut self, params: &Value, version: u64) -> Result<Value, RpcError> {
        let cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                RpcError::new(ERR_INVALID_PARAMS, "session/new requires an absolute cwd")
            })?;
        if !Path::new(cwd).is_absolute() {
            return Err(RpcError::new(
                ERR_INVALID_PARAMS,
                "session/new cwd must be an absolute path",
            ));
        }
        let mcp = normalize_acp_mcp_servers(params.get("mcpServers"), version)?;
        let handle = self
            .controller
            .create(&self.runtime, cwd, None, &mcp, &self.actor)
            .map_err(|e| control_err_to_rpc(&e, None))?;
        if version >= 2 {
            Ok(json!({
                "sessionId": handle.id,
                "configOptions": [],
                "availableCommands": [],
            }))
        } else {
            Ok(json!({ "sessionId": handle.id }))
        }
    }

    fn handle_session_list(&self, params: &Value) -> Result<Value, RpcError> {
        let cwd = params.get("cwd").and_then(Value::as_str);
        let cursor = params.get("cursor").and_then(Value::as_str);
        if let Some(c) = cursor {
            if c.parse::<usize>().is_err() {
                return Err(RpcError::new(
                    ERR_INVALID_PARAMS,
                    "Invalid session/list cursor",
                ));
            }
        }
        let page = self
            .controller
            .list_sessions(cwd, cursor)
            .map_err(|e| control_err_to_rpc(&e, None))?;
        let sessions: Vec<Value> = page
            .get("sessions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|s| {
                json!({
                    "sessionId": s.get("id").cloned().unwrap_or(Value::Null),
                    "cwd": s.get("cwd").cloned().unwrap_or(Value::Null),
                })
            })
            .collect();
        let mut out = Map::new();
        out.insert("sessions".into(), Value::Array(sessions));
        if let Some(next) = page.get("next_cursor").filter(|v| !v.is_null()) {
            out.insert("nextCursor".into(), next.clone());
        }
        Ok(Value::Object(out))
    }

    fn replay_events(
        session_id: &str,
        events: &[ControlEvent],
        version: u64,
        notifications: &mut Vec<Value>,
    ) {
        for ev in events {
            let text = ev
                .data
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if text.is_empty() {
                continue;
            }
            let msg_id = ev
                .data
                .get("message_id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("msg_{}", ev.seq));
            let update = match (ev.kind.as_str(), version) {
                ("user_message", 2..) => json!({
                    "sessionUpdate": "user_message",
                    "messageId": msg_id,
                    "content": [{"type": "text", "text": text}],
                }),
                ("user_message", _) => json!({
                    "sessionUpdate": "user_message_chunk",
                    "content": {"type": "text", "text": text},
                }),
                ("assistant_message", 2..) => json!({
                    "sessionUpdate": "agent_message",
                    "messageId": msg_id,
                    "content": [{"type": "text", "text": text}],
                }),
                ("assistant_message", _) => json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": text},
                }),
                _ => continue,
            };
            notifications.push(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": update,
                }
            }));
        }
    }

    fn handle_session_load(
        &mut self,
        params: &Value,
        notifications: &mut Vec<Value>,
    ) -> Result<Value, RpcError> {
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new(ERR_INVALID_PARAMS, "session/load requires sessionId"))?;
        let cwd = params.get("cwd").and_then(Value::as_str);
        let mcp = normalize_acp_mcp_servers(params.get("mcpServers"), 1)?;
        self.controller
            .resume(session_id, cwd, &mcp, &self.actor)
            .map_err(|e| control_err_to_rpc(&e, Some(session_id)))?;
        let events = self
            .controller
            .load_history(session_id)
            .map_err(|e| control_err_to_rpc(&e, Some(session_id)))?;
        Self::replay_events(session_id, &events, 1, notifications);
        Ok(json!({}))
    }

    fn handle_session_resume(
        &mut self,
        params: &Value,
        version: u64,
        notifications: &mut Vec<Value>,
    ) -> Result<Value, RpcError> {
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                RpcError::new(ERR_INVALID_PARAMS, "session/resume requires sessionId")
            })?;
        let cwd = params.get("cwd").and_then(Value::as_str);
        let mcp = normalize_acp_mcp_servers(params.get("mcpServers"), version)?;

        let mut want_replay = false;
        if version >= 2 {
            if let Some(rf) = params.get("replayFrom").filter(|v| !v.is_null()) {
                let rf_type = rf.get("type").and_then(Value::as_str);
                if rf_type != Some("start") {
                    return Err(RpcError::new(
                        ERR_INVALID_PARAMS,
                        format!("Unsupported replayFrom cursor type: {rf_type:?}"),
                    ));
                }
                want_replay = true;
            }
        }

        self.controller
            .resume(session_id, cwd, &mcp, &self.actor)
            .map_err(|e| control_err_to_rpc(&e, Some(session_id)))?;

        if version >= 2 {
            if want_replay {
                let events = self
                    .controller
                    .load_history(session_id)
                    .map_err(|e| control_err_to_rpc(&e, Some(session_id)))?;
                Self::replay_events(session_id, &events, 2, notifications);
                notifications.push(json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": session_id,
                        "update": { "sessionUpdate": "replay_complete" },
                    }
                }));
            }
            let state = if self.active_runs.contains_key(session_id) {
                "running"
            } else {
                "idle"
            };
            notifications.push(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": { "sessionUpdate": "state_update", "state": state },
                }
            }));
            Ok(json!({
                "configOptions": [],
                "availableCommands": [],
            }))
        } else {
            Ok(json!({}))
        }
    }

    fn handle_session_close(
        &mut self,
        params: &Value,
        version: u64,
        notifications: &mut Vec<Value>,
    ) -> Result<Value, RpcError> {
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new(ERR_INVALID_PARAMS, "session/close requires sessionId"))?;
        let had_active = self.active_runs.remove(session_id).is_some();
        self.controller
            .close_session(session_id, &self.actor)
            .map_err(|e| control_err_to_rpc(&e, Some(session_id)))?;
        if version >= 2 && had_active {
            notifications.push(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "state_update",
                        "state": "idle",
                        "stopReason": "cancelled",
                    },
                }
            }));
        }
        Ok(json!({}))
    }

    fn handle_session_prompt(
        &mut self,
        params: &Value,
        version: u64,
        notifications: &mut Vec<Value>,
    ) -> Result<Value, RpcError> {
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                RpcError::new(ERR_INVALID_PARAMS, "session/prompt requires sessionId")
            })?;
        let blocks = validate_prompt_blocks(params.get("prompt"))?;

        if version >= 2 {
            let idem_key = match params.get("idempotencyKey") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
                _ => {
                    return Err(RpcError::new(
                        ERR_INVALID_PARAMS,
                        "idempotencyKey must be a nonempty string",
                    ))
                }
            };
            if let Some(ref key) = idem_key {
                if let Some(existing_msg_id) = self
                    .v2_idempotency
                    .get(&(session_id.to_string(), key.clone()))
                {
                    return Ok(json!({ "messageId": existing_msg_id }));
                }
            }
            let req_id = idem_key
                .clone()
                .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
            let run_id = self
                .controller
                .start_turn(session_id, &blocks, &req_id, "queue", &self.actor)
                .map_err(|e| control_err_to_rpc(&e, Some(session_id)))?;
            let msg_id = format!("msg_user_{}", run_id.trim_start_matches("run_"));
            self.active_runs.insert(session_id.to_string(), run_id);
            if let Some(key) = idem_key {
                self.v2_idempotency
                    .insert((session_id.to_string(), key), msg_id.clone());
            }
            notifications.push(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "user_message",
                        "messageId": msg_id,
                        "content": blocks,
                    },
                }
            }));
            notifications.push(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "state_update",
                        "state": "running",
                    },
                }
            }));
            return Ok(json!({ "messageId": msg_id }));
        }

        // ACP v1: session/prompt blocks until the run settles and returns `{stopReason}`.
        let req_id = Uuid::new_v4().simple().to_string();
        let run_id = self
            .controller
            .start_turn(session_id, &blocks, &req_id, "queue", &self.actor)
            .map_err(|e| control_err_to_rpc(&e, Some(session_id)))?;
        self.active_runs
            .insert(session_id.to_string(), run_id.clone());
        let result = self
            .controller
            .wait(&run_id, Some(300.0))
            .map_err(|e| control_err_to_rpc(&e, Some(session_id)))?;
        self.active_runs.remove(session_id);

        if let Some(ref text) = result.final_response {
            if !text.is_empty() {
                notifications.push(json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": text },
                        },
                    }
                }));
            }
        }

        match result.state {
            RunState::Completed => {
                let stop_reason = result
                    .stop_reason
                    .as_deref()
                    .filter(|s| {
                        matches!(
                            *s,
                            "end_turn" | "max_tokens" | "max_turn_requests" | "refusal"
                        )
                    })
                    .unwrap_or("end_turn");
                Ok(json!({ "stopReason": stop_reason }))
            }
            RunState::Interrupted => Ok(json!({ "stopReason": "cancelled" })),
            RunState::Failed | RunState::Unknown => {
                let msg = result
                    .error
                    .as_ref()
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Run did not complete with confirmed native finality");
                Err(RpcError::new(ERR_INTERNAL, msg).with_data(json!({
                    "run_id": result.run_id,
                    "state": result.state,
                    "evidence": result.evidence,
                })))
            }
        }
    }

    fn handle_session_cancel(
        &mut self,
        params: &Value,
        version: u64,
        notifications: &mut Vec<Value>,
    ) -> Result<(), RpcError> {
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                RpcError::new(ERR_INVALID_PARAMS, "session/cancel requires sessionId")
            })?;
        if let Some(run_id) = self.active_runs.remove(session_id) {
            self.controller
                .interrupt(&run_id, &self.actor)
                .map_err(|e| control_err_to_rpc(&e, Some(session_id)))?;
            if version >= 2 {
                notifications.push(json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "state_update",
                            "state": "idle",
                            "stopReason": "cancelled",
                        },
                    }
                }));
            }
        }
        Ok(())
    }
}

fn v1_turn_outcome_messages(
    session_id: &str,
    req_id: Option<Value>,
    wait_res: Result<asc_core::models::RunResult, ControlError>,
) -> Vec<Value> {
    let mut out = Vec::new();
    match wait_res {
        Ok(result) => {
            if let Some(ref text) = result.final_response {
                if !text.is_empty() {
                    out.push(json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": session_id,
                            "update": {
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": text },
                            },
                        }
                    }));
                }
            }
            let outcome = match result.state {
                RunState::Completed => {
                    let stop_reason = result
                        .stop_reason
                        .as_deref()
                        .filter(|s| {
                            matches!(
                                *s,
                                "end_turn" | "max_tokens" | "max_turn_requests" | "refusal"
                            )
                        })
                        .unwrap_or("end_turn");
                    Ok(json!({ "stopReason": stop_reason }))
                }
                RunState::Interrupted => Ok(json!({ "stopReason": "cancelled" })),
                RunState::Failed | RunState::Unknown => {
                    let msg = result
                        .error
                        .as_ref()
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("Run did not complete with confirmed native finality");
                    Err(RpcError::new(ERR_INTERNAL, msg).with_data(json!({
                        "run_id": result.run_id,
                        "state": result.state,
                        "evidence": result.evidence,
                    })))
                }
            };
            if let Some(id) = req_id {
                let resp = match outcome {
                    Ok(res) => json!({"jsonrpc": "2.0", "id": id, "result": res}),
                    Err(err) => json!({"jsonrpc": "2.0", "id": id, "error": err.to_json()}),
                };
                out.push(resp);
            }
        }
        Err(err) => {
            if let Some(id) = req_id {
                let rpc_err = control_err_to_rpc(&err, Some(session_id));
                out.push(json!({"jsonrpc": "2.0", "id": id, "error": rpc_err.to_json()}));
            }
        }
    }
    out
}

fn v2_turn_outcome_notifications(
    session_id: &str,
    run_id: &str,
    wait_res: Result<asc_core::models::RunResult, ControlError>,
) -> Vec<Value> {
    let mut out = Vec::new();
    match wait_res {
        Ok(result) => {
            if let Some(ref text) = result.final_response {
                if !text.is_empty() {
                    let msg_id = format!("msg_agent_{}", run_id.trim_start_matches("run_"));
                    out.push(json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": session_id,
                            "update": {
                                "sessionUpdate": "agent_message",
                                "messageId": msg_id,
                                "content": [{"type": "text", "text": text}],
                            },
                        }
                    }));
                }
            }
            let stop_reason = match result.state {
                RunState::Completed => result
                    .stop_reason
                    .as_deref()
                    .filter(|s| {
                        matches!(
                            *s,
                            "end_turn" | "max_tokens" | "max_turn_requests" | "refusal"
                        )
                    })
                    .unwrap_or("end_turn"),
                RunState::Interrupted => "cancelled",
                RunState::Failed | RunState::Unknown => "error",
            };
            out.push(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "state_update",
                        "state": "idle",
                        "stopReason": stop_reason,
                    },
                }
            }));
        }
        Err(_) => {
            out.push(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "state_update",
                        "state": "idle",
                        "stopReason": "error",
                    },
                }
            }));
        }
    }
    out
}

/// Serve JSON-RPC 2.0 ACP v1/v2 over newline-delimited stdio until EOF.
///
/// Runs `controller.wait(...)` on scoped background threads so:
/// - ACP v1 stays responsive to `session/cancel` while a prompt turn is active.
/// - ACP v2 emits `agent_message` + `state_update: idle` when a turn settles.
pub fn serve_stdio(
    controller: &dyn SessionController,
    runtime: &str,
    actor: &str,
) -> Result<(), ControlError> {
    use std::sync::{mpsc, Arc, Mutex};

    let (out_tx, out_rx) = mpsc::channel::<Value>();
    let active_runs: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));

    std::thread::scope(|scope| -> Result<(), ControlError> {
        let writer_handle = scope.spawn(move || {
            let stdout = io::stdout();
            let mut out = stdout.lock();
            while let Ok(msg) = out_rx.recv() {
                let _ = writeln!(out, "{msg}");
                let _ = out.flush();
            }
        });

        let mut agent = ControlAgent::new(controller, runtime, actor);
        let stdin = io::stdin();

        for line_res in stdin.lock().lines() {
            let line = line_res
                .map_err(|e| ControlError::unavailable(format!("ACP stdin read failed: {e}")))?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parsed: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    let _ = out_tx.send(json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": RpcError::new(-32700, format!("Parse error: {e}")).to_json(),
                    }));
                    continue;
                }
            };

            let is_prompt = parsed.get("method").and_then(Value::as_str) == Some("session/prompt");
            let is_cancel = parsed.get("method").and_then(Value::as_str) == Some("session/cancel");

            if is_cancel {
                if let Ok(guard) = active_runs.lock() {
                    agent.active_runs = guard.clone();
                }
            }

            if is_prompt && agent.negotiated_version() == Some(1) {
                let req_id = parsed.get("id").cloned();
                let params = parsed.get("params").cloned().unwrap_or_else(|| json!({}));
                let session_id = match params.get("sessionId").and_then(Value::as_str) {
                    Some(s) => s.to_string(),
                    None => {
                        if let Some(id) = req_id {
                            let err = RpcError::new(
                                ERR_INVALID_PARAMS,
                                "session/prompt requires sessionId",
                            );
                            let _ = out_tx
                                .send(json!({"jsonrpc": "2.0", "id": id, "error": err.to_json()}));
                        }
                        continue;
                    }
                };
                let blocks = match validate_prompt_blocks(params.get("prompt")) {
                    Ok(b) => b,
                    Err(err) => {
                        if let Some(id) = req_id {
                            let _ = out_tx
                                .send(json!({"jsonrpc": "2.0", "id": id, "error": err.to_json()}));
                        }
                        continue;
                    }
                };
                agent.saw_non_init_request = true;
                let req_uuid = Uuid::new_v4().simple().to_string();
                match controller.start_turn(&session_id, &blocks, &req_uuid, "queue", actor) {
                    Ok(run_id) => {
                        agent.active_runs.insert(session_id.clone(), run_id.clone());
                        if let Ok(mut guard) = active_runs.lock() {
                            guard.insert(session_id.clone(), run_id.clone());
                        }
                        let tx_w = out_tx.clone();
                        let active_w = Arc::clone(&active_runs);
                        scope.spawn(move || {
                            let wait_res = controller.wait(&run_id, Some(300.0));
                            if let Ok(mut guard) = active_w.lock() {
                                if guard.get(&session_id).map(String::as_str) == Some(&run_id) {
                                    guard.remove(&session_id);
                                }
                            }
                            for msg in v1_turn_outcome_messages(&session_id, req_id, wait_res) {
                                let _ = tx_w.send(msg);
                            }
                        });
                    }
                    Err(e) => {
                        if let Some(id) = req_id {
                            let err = control_err_to_rpc(&e, Some(&session_id));
                            let _ = out_tx
                                .send(json!({"jsonrpc": "2.0", "id": id, "error": err.to_json()}));
                        }
                    }
                }
                continue;
            }

            let (notifications, response) = agent.handle_message(&parsed);
            for notif in notifications {
                let _ = out_tx.send(notif);
            }
            if let Some(resp) = response {
                let _ = out_tx.send(resp);
            }

            if is_prompt && agent.negotiated_version().is_some_and(|v| v >= 2) {
                if let Some(session_id) = parsed
                    .get("params")
                    .and_then(|p| p.get("sessionId"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                {
                    if let Some(run_id) = agent.active_runs.get(&session_id).cloned() {
                        if let Ok(mut guard) = active_runs.lock() {
                            guard.insert(session_id.clone(), run_id.clone());
                        }
                        let tx_w = out_tx.clone();
                        let active_w = Arc::clone(&active_runs);
                        scope.spawn(move || {
                            let wait_res = controller.wait(&run_id, Some(300.0));
                            let still_active = active_w
                                .lock()
                                .ok()
                                .map(|mut guard| {
                                    if guard.get(&session_id).map(String::as_str) == Some(&run_id) {
                                        guard.remove(&session_id);
                                        true
                                    } else {
                                        false
                                    }
                                })
                                .unwrap_or(true);
                            if still_active {
                                for msg in
                                    v2_turn_outcome_notifications(&session_id, &run_id, wait_res)
                                {
                                    let _ = tx_w.send(msg);
                                }
                            }
                        });
                    }
                }
            } else if is_cancel {
                if let Ok(mut guard) = active_runs.lock() {
                    *guard = agent.active_runs.clone();
                }
            }
        }

        drop(out_tx);
        let _ = writer_handle.join();
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use asc_core::models::{RunResult, SessionHandle};

    struct FakeController {
        supports_mcp: bool,
    }

    impl SessionController for FakeController {
        fn capabilities(&self, runtime: &str) -> Result<Value, ControlError> {
            Ok(json!({
                "id": runtime,
                "mcp_configuration": self.supports_mcp,
                "available": true,
            }))
        }
        fn create(
            &self,
            runtime: &str,
            cwd: &str,
            _model: Option<&str>,
            _mcp_servers: &[Value],
            _actor: &str,
        ) -> Result<SessionHandle, ControlError> {
            Ok(SessionHandle {
                id: "ses_test1".into(),
                runtime: runtime.into(),
                cwd: cwd.into(),
                native_id: None,
                instance_id: None,
            })
        }
        fn resume(
            &self,
            session_id: &str,
            cwd: Option<&str>,
            _mcp_servers: &[Value],
            _actor: &str,
        ) -> Result<SessionHandle, ControlError> {
            Ok(SessionHandle {
                id: session_id.into(),
                runtime: "codex".into(),
                cwd: cwd.unwrap_or("/tmp").into(),
                native_id: None,
                instance_id: None,
            })
        }
        fn start_turn(
            &self,
            _session_id: &str,
            _prompt: &[Value],
            _request_id: &str,
            _on_busy: &str,
            _actor: &str,
        ) -> Result<String, ControlError> {
            Ok("run_1234abcd".into())
        }
        fn events(&self, _run_id: &str, _after: i64, _limit: usize) -> Result<Value, ControlError> {
            Ok(json!({"events": [], "next_cursor": 0, "has_more": false}))
        }
        fn wait(
            &self,
            run_id: &str,
            _timeout_secs: Option<f64>,
        ) -> Result<RunResult, ControlError> {
            Ok(RunResult {
                run_id: run_id.into(),
                state: RunState::Completed,
                final_response: Some("hello from agent".into()),
                stop_reason: Some("end_turn".into()),
                error: None,
                evidence: "native".into(),
            })
        }
        fn interrupt(&self, _run_id: &str, _actor: &str) -> Result<(), ControlError> {
            Ok(())
        }
        fn close_session(&self, _session_id: &str, _actor: &str) -> Result<(), ControlError> {
            Ok(())
        }
        fn list_sessions(
            &self,
            _cwd: Option<&str>,
            _cursor: Option<&str>,
        ) -> Result<Value, ControlError> {
            Ok(json!({"sessions": [{"id": "ses_test1", "cwd": "/tmp"}], "next_cursor": null}))
        }
        fn load_history(&self, session_id: &str) -> Result<Vec<ControlEvent>, ControlError> {
            let mut data = Map::new();
            data.insert("text".into(), Value::String("replayed hi".into()));
            Ok(vec![ControlEvent {
                seq: 1,
                kind: "assistant_message".into(),
                session_id: session_id.into(),
                run_id: None,
                data,
                evidence: "native".into(),
                generation: "g1".into(),
            }])
        }
    }

    #[test]
    fn baseline_refuses_non_mcp_runtime() {
        let ctrl = FakeController {
            supports_mcp: false,
        };
        let err = require_stdio_mcp_baseline(&ctrl, "pi").expect_err("must refuse pi");
        assert_eq!(err.code, "unsupported");
    }

    #[test]
    fn v1_initialize_prompt_and_load_flow() {
        let ctrl = FakeController { supports_mcp: true };
        let mut agent = ControlAgent::new(&ctrl, "codex", "acp-test");

        // Pre-init request rejected with -32600
        let (_, pre) =
            agent.handle_message(&json!({"jsonrpc": "2.0", "id": 1, "method": "session/list"}));
        assert_eq!(pre.unwrap()["error"]["code"], ERR_INVALID_REQUEST);

        // Initialize v1
        let (_, init) = agent.handle_message(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "initialize",
            "params": {"protocolVersion": 1}
        }));
        let init_res = init.unwrap();
        assert_eq!(init_res["result"]["protocolVersion"], 1);
        assert_eq!(init_res["result"]["agentCapabilities"]["loadSession"], true);

        // v1 session/prompt blocks and returns stopReason + agent_message_chunk
        let (notifs, resp) = agent.handle_message(&json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": {"sessionId": "ses_test1", "prompt": [{"type": "text", "text": "ping"}]}
        }));
        assert_eq!(resp.unwrap()["result"]["stopReason"], "end_turn");
        assert_eq!(notifs.len(), 1);
        assert_eq!(
            notifs[0]["params"]["update"]["sessionUpdate"],
            "agent_message_chunk"
        );
    }

    #[test]
    fn v2_negotiation_prompt_ack_resume_replay_and_errors() {
        let ctrl = FakeController { supports_mcp: true };
        let mut agent = ControlAgent::new(&ctrl, "codex", "acp-test");

        // Unsupported version 0 -> -32022
        let (_, bad_ver) = agent.handle_message(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": 0}
        }));
        assert_eq!(bad_ver.unwrap()["error"]["code"], ERR_UNSUPPORTED_VERSION);

        // Negotiate v2 (even when client asks for v3)
        let (_, init) = agent.handle_message(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "initialize",
            "params": {"protocolVersion": 3, "info": {"name": "c", "version": "1"}, "capabilities": {}}
        }));
        let init_res = init.unwrap();
        assert_eq!(init_res["result"]["protocolVersion"], 2);
        assert_eq!(
            init_res["result"]["capabilities"]["session"]["mcp"]["stdio"],
            json!({})
        );

        // session/load removed in v2 -> -32601
        let (_, load_err) = agent.handle_message(&json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/load",
            "params": {"sessionId": "ses_test1"}
        }));
        assert_eq!(load_err.unwrap()["error"]["code"], ERR_METHOD_NOT_FOUND);

        // v2 session/resume with replayFrom: start emits replay + replay_complete + state_update
        let (notifs, res) = agent.handle_message(&json!({
            "jsonrpc": "2.0", "id": 4, "method": "session/resume",
            "params": {"sessionId": "ses_test1", "cwd": "/tmp", "replayFrom": {"type": "start"}}
        }));
        assert!(res.unwrap()["result"]["configOptions"].is_array());
        assert_eq!(notifs.len(), 3);
        assert_eq!(
            notifs[0]["params"]["update"]["sessionUpdate"],
            "agent_message"
        );
        assert_eq!(
            notifs[1]["params"]["update"]["sessionUpdate"],
            "replay_complete"
        );
        assert_eq!(
            notifs[2]["params"]["update"]["sessionUpdate"],
            "state_update"
        );

        // v2 session/prompt returns immediate messageId + idempotencyKey convergence
        let (p_notifs, p_resp) = agent.handle_message(&json!({
            "jsonrpc": "2.0", "id": 5, "method": "session/prompt",
            "params": {
                "sessionId": "ses_test1",
                "idempotencyKey": "k1",
                "prompt": [{"type": "text", "text": "hello v2"}]
            }
        }));
        let msg_id = p_resp.unwrap()["result"]["messageId"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(msg_id.starts_with("msg_user_"));
        assert_eq!(
            p_notifs[0]["params"]["update"]["sessionUpdate"],
            "user_message"
        );
        assert_eq!(
            p_notifs[1]["params"]["update"]["sessionUpdate"],
            "state_update"
        );
        assert_eq!(p_notifs[1]["params"]["update"]["state"], "running");

        // Retry with same idempotencyKey returns original messageId without new updates
        let (retry_notifs, retry_resp) = agent.handle_message(&json!({
            "jsonrpc": "2.0", "id": 6, "method": "session/prompt",
            "params": {
                "sessionId": "ses_test1",
                "idempotencyKey": "k1",
                "prompt": [{"type": "text", "text": "hello v2"}]
            }
        }));
        assert!(retry_notifs.is_empty());
        assert_eq!(retry_resp.unwrap()["result"]["messageId"], msg_id);
    }
}
