//! Pure-Rust foundation and session-control engine for `agent-session-control`.
//!
//! Core APIs are lightweight and side-effect free: inspecting capabilities,
//! describing CLI commands, or building launch plans never spawns processes,
//! creates storage, or mutates global runtime configuration.

pub mod describe;
pub mod errors;
pub mod models;
pub mod runtime;

pub use errors::{
    ok_envelope, ControlError, Envelope, ErrorPayload, CODE_CONFLICT, CODE_CREATE_EXHAUSTED,
    CODE_IDEMPOTENCY_CONFLICT, CODE_LOST_OWNERSHIP, CODE_MODEL_UNSUPPORTED, CODE_NOT_AUTHORIZED,
    CODE_NOT_FOUND, CODE_STORE_TOO_NEW, CODE_TERMINAL_RUN, CODE_TIMEOUT, CODE_UNAVAILABLE,
    CODE_UNCERTAIN_DELIVERY, CODE_UNSUPPORTED, CODE_UPSTREAM_FAILURE, CODE_USAGE, EXIT_AUTH,
    EXIT_CONFLICT, EXIT_ERROR, EXIT_NOT_FOUND, EXIT_TIMEOUT, EXIT_USAGE,
};
pub use models::{
    normalize_prompt, prompt_text, resource_link, text_block, ContentBlock, ControlEvent,
    RunResult, RunState, SessionHandle, LEGACY_RESOURCE_BLOCK, RESOURCE_LINK_BLOCK, TEXT_BLOCK,
};
pub use runtime::{
    builtin_profiles, describe_runtimes, is_available, McpChannel, McpDescriptor,
    RuntimeDescriptor, RuntimeProfile, BUILTIN_RUNTIME_IDS,
};

pub const PACKAGE_NAME: &str = "agent-session-control";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Linked `sesskit-core` library version (`Cargo.toml` git pin).
pub fn sesskit_core_version() -> &'static str {
    sesskit_core::TOOL_VERSION
}

/// Compile-time link check confirming `sesskit-core` is wired directly into `asc-core`.
pub fn sesskit_core_linked() -> bool {
    !sesskit_core_version().is_empty()
}
