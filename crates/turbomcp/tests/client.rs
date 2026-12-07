//! Consolidated `client` integration test suite.
#![cfg(all(feature = "server", feature = "client"))]

mod support;

#[path = "client/audit_regressions.rs"]
mod audit_regressions;
#[path = "client/cancellation.rs"]
mod cancellation;
#[path = "client/child_process.rs"]
mod child_process;
#[path = "client/client_call_options.rs"]
mod client_call_options;
#[path = "client/client_elicitation.rs"]
mod client_elicitation;
#[path = "client/client_extension.rs"]
mod client_extension;
#[path = "client/client_input_routing.rs"]
mod client_input_routing;
#[path = "client/client_robustness.rs"]
mod client_robustness;
#[path = "client/client_server_stdio.rs"]
mod client_server_stdio;
#[path = "client/client_subscriptions.rs"]
mod client_subscriptions;
#[path = "client/interceptors.rs"]
mod interceptors;
#[path = "client/lifecycle_hooks.rs"]
mod lifecycle_hooks;
#[path = "client/resource_prompt_metadata.rs"]
mod resource_prompt_metadata;
#[path = "client/response_cache.rs"]
mod response_cache;
#[path = "client/result_meta.rs"]
mod result_meta;
#[path = "client/server_config.rs"]
mod server_config;
#[path = "client/server_limits.rs"]
mod server_limits;
#[path = "client/tasks_input_legacy.rs"]
mod tasks_input_legacy;
#[path = "client/testing_harness.rs"]
mod testing_harness;
#[path = "client/tool_call_ergonomics.rs"]
mod tool_call_ergonomics;
#[path = "client/tool_metadata.rs"]
mod tool_metadata;
#[path = "client/tool_protocol_errors.rs"]
mod tool_protocol_errors;
#[path = "client/typed_elicitation.rs"]
mod typed_elicitation;
