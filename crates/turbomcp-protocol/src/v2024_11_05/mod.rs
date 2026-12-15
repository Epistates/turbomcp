//! MCP `2024-11-05`, spoken by the client to servers that predate `2025-06-18`.
//!
//! The [`types`] module is `@generated` by `turbomcp-codegen` — do not edit.
//! [`convert`] holds the hand-written step-downs the client needs for what it
//! sends; servers never answer on this revision.

pub mod convert;
pub mod types;
