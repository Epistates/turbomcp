//! Tools added while the server runs, and the notification that tells
//! clients their list is stale.
//!
//! `#[server]` fixes the tool set at compile time. When it comes from
//! somewhere else (a plugin directory, a database, a config file reloaded
//! live), implement [`WithTools`] yourself: `list_tools` reads the current
//! set and `call_tool` dispatches into it. The server's notifier then sends
//! `notifications/tools/list_changed`.
//!
//! ```text
//! cargo run -p turbomcp --example runtime_tools --features client
//! ```

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use serde_json::{Value, json};
use turbomcp::client::{ClientBuilder, ConnectMode, SubscriptionEvent};
use turbomcp::prelude::*;

/// A tool that answers with a fixed reply, standing in for whatever a
/// plugin does.
struct Canned {
    description: String,
    reply: String,
}

/// The tool set, shared between the server and whatever changes it.
#[derive(Clone, Default)]
struct Registry {
    tools: Arc<RwLock<BTreeMap<String, Canned>>>,
}

impl Registry {
    fn add(&self, name: &str, description: &str, reply: &str) {
        self.tools.write().expect("registry lock").insert(
            name.to_owned(),
            Canned {
                description: description.to_owned(),
                reply: reply.to_owned(),
            },
        );
    }
}

impl McpServerCore for Registry {
    fn server_info(&self) -> Implementation {
        Implementation::new("plugins", "1.0.0")
    }
}

impl WithTools for Registry {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        let schema: Value = json!({ "type": "object" });
        let tools = self.tools.read().expect("registry lock");
        Ok(neutral::ListToolsResult::new(
            tools
                .iter()
                .map(|(name, tool)| {
                    neutral::Tool::new(name, schema.clone()).with_description(&tool.description)
                })
                .collect(),
        ))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        let tools = self.tools.read().expect("registry lock");
        let tool = tools
            .get(&params.name)
            .ok_or_else(|| McpError::tool_not_found(&params.name))?;
        Ok(neutral::CallToolResult::new(vec![neutral::Content::text(
            &tool.reply,
        )]))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let registry = Registry::default();
    registry.add("ping", "Answer pong.", "pong");

    // `with_tools()` is what `#[server]` writes for you: it routes the
    // `tools/*` methods to the `WithTools` impl and advertises `tools`.
    let server = ServerBuilder::new(registry.clone())
        .with_tools()
        .into_runtime();
    let notifier = server.notifier();
    let client = turbomcp::testing::connect(
        server,
        ClientBuilder::new("example-host", "1.0.0").with_connect_mode(ConnectMode::Stateless),
    )
    .await?;
    println!("tools: {:?}", names(&client).await?);

    // On the stateless revision a client asks for change notifications with
    // `subscriptions/listen`. (On the stateful ones they arrive unasked, at
    // the client's `NotificationHandler`.)
    let mut changes = client
        .listen(neutral::SubscriptionFilter::all_list_changed())
        .await?;

    registry.add("time", "The time of day.", "noon");
    notifier.tools_list_changed();

    match changes.next().await {
        Some(SubscriptionEvent::ToolsListChanged) => {
            println!(
                "told the tool list changed; tools: {:?}",
                names(&client).await?
            );
        }
        other => return Err(format!("expected a tool list change, got {other:?}").into()),
    }
    let reply = client.call_tool("time").arguments(json!({})).await?;
    println!("time -> {}", reply.text_content().unwrap_or_default());

    changes.cancel();
    client.close().await;
    Ok(())
}

async fn names(
    client: &turbomcp::client::Client,
) -> Result<Vec<String>, turbomcp::client::ClientError> {
    Ok(client
        .list_all_tools()
        .await?
        .into_iter()
        .map(|t| t.name)
        .collect())
}
