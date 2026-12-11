//! Consolidated `extensions` integration test suite.
#![cfg(feature = "server")]

mod support;

#[cfg(all(feature = "client", feature = "ext-apps", feature = "ext-apps-client"))]
#[path = "extensions/apps.rs"]
mod apps;
#[cfg(all(
    feature = "client",
    feature = "ext-events",
    feature = "ext-events-client"
))]
#[path = "extensions/events.rs"]
mod events;
#[cfg(all(feature = "client", feature = "ext-tasks"))]
#[path = "extensions/ext_tasks.rs"]
mod ext_tasks;
#[cfg(feature = "simd")]
#[path = "extensions/simd_facade.rs"]
mod simd_facade;
#[cfg(all(feature = "client", feature = "ext-skills"))]
#[path = "extensions/skills.rs"]
mod skills;
#[cfg(all(feature = "client", feature = "ext-tasks"))]
#[path = "extensions/task_wire_contract.rs"]
mod task_wire_contract;
#[cfg(feature = "telemetry")]
#[path = "extensions/telemetry_facade.rs"]
mod telemetry_facade;
