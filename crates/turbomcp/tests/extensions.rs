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

#[cfg(all(
    feature = "client",
    any(
        feature = "telemetry",
        feature = "ext-tasks",
        feature = "ext-skills",
        all(feature = "ext-events", feature = "ext-events-client"),
        all(feature = "ext-apps", feature = "ext-apps-client")
    )
))]
async fn checked_connect(
    server: impl turbomcp::testing::TestServer,
    client: turbomcp::client::ClientBuilder,
) -> turbomcp::client::ClientResult<turbomcp::client::Client> {
    use turbomcp_service::Serve as _;
    use turbomcp_wire_check::CheckedTransport;
    let (server_end, client_end) = turbomcp::testing::pair();
    let handle = server.into_handle();
    tokio::spawn(async move {
        CheckedTransport::new(server_end)
            .serve(handle)
            .await
            .unwrap();
    });
    client.connect(CheckedTransport::new(client_end)).await
}
