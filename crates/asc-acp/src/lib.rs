//! ACP v1 (`schema-v1.27.0`) stdio protocol adapter for `agent-session-control`.
//!
//! Full protocol framing and `ControlAgent` implementation are scheduled for
//! Milestone M4 (`docs/RUST_REWRITE_DESIGN.md`).

/// Pinned ACP wire major version.
pub const ACP_WIRE_MAJOR: u32 = 1;

/// Pinned released ACP schema baseline.
pub const ACP_SCHEMA_BASELINE: &str = "schema-v1.27.0";
