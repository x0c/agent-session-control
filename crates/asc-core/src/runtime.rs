//! Built-in runtime capability profiles and PATH availability probes.
//!
//! Pure launch/resume plan generation and MCP encoding will be ported in M2;
//! M1 provides the exact built-in runtime registry and `describe_runtimes()`
//! projection required for `doctor` CLI parity.

use std::env;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::models::{RESOURCE_LINK_BLOCK, TEXT_BLOCK};

pub const BUILTIN_RUNTIME_IDS: &[&str] =
    &["claude", "codex", "opencode", "cursor", "pi", "antigravity"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpChannel {
    Unsupported,
    Env,
    Flag,
    Override,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpDescriptor {
    pub channel: McpChannel,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeProfile {
    pub id: &'static str,
    pub display_name: &'static str,
    pub executable: &'static str,
    pub executable_aliases: &'static [&'static str],
    pub interrupt_keys: &'static [&'static str],
    pub model_flag: Option<&'static str>,
    pub session_id_flag: Option<&'static str>,
    pub supports_mcp: bool,
    pub mcp_channel: McpChannel,
    pub mcp_target: &'static str,
    pub auto_approve_args: &'static [&'static str],
    pub composer_parser: &'static str,
    pub limitations: &'static [&'static str],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeDescriptor {
    pub id: String,
    pub display_name: String,
    pub executable: String,
    pub executable_aliases: Vec<String>,
    pub available: bool,
    pub interrupt_keys: Vec<String>,
    pub model_selection: bool,
    pub model_flag: Option<String>,
    pub session_id_assignment: bool,
    pub mcp_configuration: bool,
    pub mcp: Option<McpDescriptor>,
    pub prompt_blocks: Vec<String>,
    pub auto_approve_args: Vec<String>,
    pub composer_parser: String,
    pub limitations: Vec<String>,
}

pub fn builtin_profiles() -> Vec<RuntimeProfile> {
    vec![
        RuntimeProfile {
            id: "claude",
            display_name: "Claude",
            executable: "claude",
            executable_aliases: &[],
            interrupt_keys: &["Escape"],
            model_flag: Some("--model"),
            session_id_flag: Some("--session-id"),
            supports_mcp: true,
            mcp_channel: McpChannel::Flag,
            mcp_target: "--mcp-config",
            auto_approve_args: &["--dangerously-skip-permissions"],
            composer_parser: "between_rules",
            limitations: &[
                "First launch in an untrusted directory shows Claude's workspace-trust dialog (default 'No, exit'); the library refuses to inject through it, so a fresh directory needs a one-time trust confirmation (host hook or human) before the first submission. Claude itself remembers the choice; the headless -p mode skips the dialog.",
                "Auto-approval is omitted when running as uid 0 outside a sandbox; the runtime itself rejects the flag there.",
                "MCP travels on argv as a --mcp-config document plus --strict-mcp-config; server env values travel only as ${NAME} references resolved from the private process env, never as inline secrets. Flags are process-level (shared with hosted argv); live delivery proven headless via -p, interactive TUI delivery pending host run.",
            ],
        },
        RuntimeProfile {
            id: "codex",
            display_name: "Codex",
            executable: "codex",
            executable_aliases: &[],
            interrupt_keys: &["Escape"],
            model_flag: Some("--model"),
            session_id_flag: None,
            supports_mcp: true,
            mcp_channel: McpChannel::Override,
            mcp_target: "mcp_servers",
            auto_approve_args: &["--dangerously-bypass-approvals-and-sandbox"],
            composer_parser: "codex_chevron",
            limitations: &[
                "MCP travels on argv (-c mcp_servers.<name>.* overrides); server env values travel only in the private process env and are forwarded by name via env_vars, never as inline secrets. Overrides are per-invocation (shared with hosted argv); live delivery proven headless via exec, interactive TUI delivery pending host run.",
            ],
        },
        RuntimeProfile {
            id: "opencode",
            display_name: "OpenCode",
            executable: "opencode",
            executable_aliases: &[],
            interrupt_keys: &["Escape", "Escape"],
            model_flag: Some("--model"),
            session_id_flag: None,
            supports_mcp: true,
            mcp_channel: McpChannel::Env,
            mcp_target: "OPENCODE_CONFIG_CONTENT",
            auto_approve_args: &["--auto"],
            composer_parser: "opencode_bars",
            limitations: &[
                "Per-launch model selection passes the opencode 1.19.5 root-command -m/--model (provider/model format). The hosted root command accepts the flag and the selected model shows in the TUI model selector; an actual model turn (which spends quota) was not run, so turn-level effect stays unverified. Model requests are never silently remapped to another model.",
                "MCP travels in the private process env (OPENCODE_CONFIG_CONTENT). Offline on opencode 1.19.5: debug config resolves the document and mcp list attempts its servers with no extra flag; the pre-1.19 --standalone private-server flag no longer exists and is never passed. Live model-backed delivery has not been re-verified on 1.19.5, and no persistent config is ever written.",
            ],
        },
        RuntimeProfile {
            id: "cursor",
            display_name: "Cursor",
            executable: "agent",
            executable_aliases: &["cursor-agent"],
            interrupt_keys: &["C-c"],
            model_flag: Some("--model"),
            session_id_flag: None,
            supports_mcp: false,
            mcp_channel: McpChannel::Unsupported,
            mcp_target: "",
            auto_approve_args: &["--force", "--trust"],
            composer_parser: "cursor_arrow",
            limitations: &[
                "MCP servers come only from persistent .cursor/mcp.json files; per-launch MCP configuration is unsupported and refused.",
            ],
        },
        RuntimeProfile {
            id: "pi",
            display_name: "Pi",
            executable: "pi",
            executable_aliases: &[],
            interrupt_keys: &["Escape"],
            model_flag: Some("--model"),
            session_id_flag: None,
            supports_mcp: false,
            mcp_channel: McpChannel::Unsupported,
            mcp_target: "",
            auto_approve_args: &["--approve"],
            composer_parser: "between_rules",
            limitations: &[
                "Resume addresses the native history path, not the short session id.",
                "MCP servers come only from persistent mcp.json files; per-launch MCP configuration is unsupported and refused.",
            ],
        },
        RuntimeProfile {
            id: "antigravity",
            display_name: "Antigravity",
            executable: "agy",
            executable_aliases: &[],
            interrupt_keys: &["Escape"],
            model_flag: Some("--model"),
            session_id_flag: None,
            supports_mcp: false,
            mcp_channel: McpChannel::Unsupported,
            mcp_target: "",
            auto_approve_args: &["--dangerously-skip-permissions"],
            composer_parser: "antigravity",
            limitations: &[
                "MCP servers come only from persistent mcp_config.json files; --settings rejects mcpServers, so per-launch MCP configuration is unsupported and refused.",
                "Untrusted workspaces show a confirmation prompt on first launch; trust the workspace before automated pane input.",
            ],
        },
    ]
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn which_on_path(binary: &str) -> bool {
    let path_var = match env::var_os("PATH") {
        Some(v) => v,
        None => return false,
    };
    env::split_paths(&path_var).any(|dir| is_executable_file(&dir.join(binary)))
}

/// Whether the runtime executable (or one of its aliases) resolves on `PATH`.
pub fn is_available(profile: &RuntimeProfile) -> bool {
    std::iter::once(profile.executable)
        .chain(profile.executable_aliases.iter().copied())
        .any(which_on_path)
}

pub fn describe_runtime(profile: &RuntimeProfile) -> RuntimeDescriptor {
    let mcp = if profile.supports_mcp && profile.mcp_channel != McpChannel::Unsupported {
        Some(McpDescriptor {
            channel: profile.mcp_channel,
            target: profile.mcp_target.to_string(),
        })
    } else {
        None
    };
    RuntimeDescriptor {
        id: profile.id.to_string(),
        display_name: profile.display_name.to_string(),
        executable: profile.executable.to_string(),
        executable_aliases: profile
            .executable_aliases
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        available: is_available(profile),
        interrupt_keys: profile
            .interrupt_keys
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        model_selection: profile.model_flag.is_some(),
        model_flag: profile.model_flag.map(str::to_string),
        session_id_assignment: profile.session_id_flag.is_some(),
        mcp_configuration: profile.supports_mcp,
        mcp,
        prompt_blocks: vec![TEXT_BLOCK.to_string(), RESOURCE_LINK_BLOCK.to_string()],
        auto_approve_args: profile
            .auto_approve_args
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        composer_parser: profile.composer_parser.to_string(),
        limitations: profile
            .limitations
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
    }
}

pub fn describe_runtimes() -> Vec<RuntimeDescriptor> {
    builtin_profiles().iter().map(describe_runtime).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_runtime_order_matches_contract() {
        let ids: Vec<&str> = builtin_profiles().into_iter().map(|p| p.id).collect();
        assert_eq!(ids, BUILTIN_RUNTIME_IDS);
    }
}
