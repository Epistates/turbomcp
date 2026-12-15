//! Consolidated `server` integration test suite.
#![cfg(feature = "server")]

mod support;

#[path = "server/completion_marker.rs"]
mod completion_marker;
#[path = "server/component_tags.rs"]
mod component_tags;
#[path = "server/composite.rs"]
mod composite;
#[path = "server/error_masking.rs"]
mod error_masking;
#[cfg(feature = "client")]
#[path = "server/macro_expressions.rs"]
mod macro_expressions;
#[path = "server/macro_markers.rs"]
mod macro_markers;
#[path = "server/macro_naming.rs"]
mod macro_naming;
#[path = "server/middleware.rs"]
mod middleware;
#[path = "server/multimodal_returns.rs"]
mod multimodal_returns;
#[path = "server/protocol_selection.rs"]
mod protocol_selection;
// Public, or `ambiguous_glob_reexports` doesn't look at its re-exports.
#[path = "server/public_api_names.rs"]
pub mod public_api_names;
#[path = "server/public_api_traits.rs"]
mod public_api_traits;
#[path = "server/resource_templates.rs"]
mod resource_templates;
#[path = "server/structured_output.rs"]
mod structured_output;
#[path = "server/testing_serve.rs"]
mod testing_serve;
#[path = "server/tool_scopes.rs"]
mod tool_scopes;
#[path = "server/tool_task_marker.rs"]
mod tool_task_marker;
#[path = "server/tool_transform.rs"]
mod tool_transform;
#[path = "server/visibility.rs"]
mod visibility;
