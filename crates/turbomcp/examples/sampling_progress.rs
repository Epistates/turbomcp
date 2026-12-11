//! Server-to-client requests and notifications, both halves in one process:
//! a tool that asks the client's model for a completion (sampling) and
//! reports progress while it works, and argument completion for a prompt.
//!
//! ```text
//! cargo run -p turbomcp --example sampling_progress --features client
//! ```
//!
//! The server half is what a real server writes; the client half stands in
//! for a host (an IDE, a chat app) that owns the model.

use serde_json::json;
use turbomcp::client::{
    CallOptions, ClientBuilder, ClientResult, HandlerContext, SamplingHandler, async_trait,
};
use turbomcp::prelude::*;

const LANGUAGES: &[&str] = &["english", "esperanto", "estonian", "french", "german"];

#[derive(Clone)]
struct Writer;

#[server(name = "writer", version = "1.0.0")]
impl Writer {
    /// Write a haiku about `topic`, with the client's model.
    #[tool]
    async fn haiku(&self, ctx: &CallToolContext, topic: String) -> McpResult<String> {
        // Sampling borrows the client's model: the server needs no API key,
        // and the host decides which model runs and whether to allow it. The
        // key names this request, so on the stateless revision (where the
        // client answers and calls the tool again) the answer finds its way
        // back to it.
        let reply = ctx
            .client
            .create_message(
                "draft",
                neutral::CreateMessageParams::new(
                    vec![neutral::SamplingMessage::text(
                        neutral::Role::User,
                        format!("A haiku about {topic}, please."),
                    )],
                    100,
                ),
            )
            .await?;
        let draft = match reply.content.first() {
            Some(neutral::SamplingContent::Media(neutral::Content::Text { text, .. })) => {
                text.clone()
            }
            _ => return Err(McpError::internal("the model answered without text")),
        };

        // Progress reaches the client only when it asked for it (a
        // `progressToken` on the call); otherwise `report` does nothing.
        for (line, total) in [(1.0, 3.0), (2.0, 3.0), (3.0, 3.0)] {
            ctx.progress
                .report(line, Some(total), Some("polishing a line"))
                .await;
        }
        Ok(draft)
    }

    /// A greeting in a language.
    #[prompt]
    async fn greet(&self, language: String) -> String {
        format!("Say hello in {language}.")
    }

    /// Suggest values for the `greet` prompt's `language` as the user types.
    #[completion]
    async fn complete(
        &self,
        params: neutral::CompleteParams,
    ) -> McpResult<neutral::CompleteResult> {
        let typed = params.argument.value.to_lowercase();
        Ok(neutral::CompleteResult::new(
            LANGUAGES
                .iter()
                .filter(|l| l.starts_with(&typed))
                .map(|l| (*l).to_owned())
                .collect(),
        ))
    }
}

/// The host's side of sampling: in a real host this shows the request to the
/// user and runs their model. Registering the handler is what tells servers
/// the client can sample.
struct Model;

#[async_trait]
impl SamplingHandler for Model {
    async fn create_message(
        &self,
        _ctx: &HandlerContext,
        params: neutral::CreateMessageParams,
    ) -> ClientResult<neutral::CreateMessageResult> {
        println!("  model asked for at most {} tokens", params.max_tokens);
        Ok(neutral::CreateMessageResult::text(
            "example-model",
            "An old silent pond\nA frog jumps into the pond\nSplash! Silence again",
        ))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = turbomcp::testing::connect(
        Writer.into_server(),
        ClientBuilder::new("example-host", "1.0.0").with_sampling(Model),
    )
    .await?;

    // Ask for progress on this call: `on_progress` sends a `progressToken`
    // and hands each report to the closure.
    let options = CallOptions::new().on_progress(|p| {
        println!(
            "  progress {}/{}: {}",
            p.progress,
            p.total.unwrap_or_default(),
            p.message.as_deref().unwrap_or_default()
        );
    });
    let result = client
        .call_tool("haiku")
        .arguments(json!({ "topic": "ponds" }))
        .options(&options)
        .await?;
    println!("haiku:\n{}", result.text_content().unwrap_or_default());

    // Completion: what a host's prompt picker calls as the user types "es".
    let suggestions = client
        .complete(neutral::CompleteParams::new(
            neutral::CompletionReference::prompt("greet"),
            neutral::CompletionArgument::new("language", "es"),
        ))
        .await?;
    println!("languages starting with \"es\": {:?}", suggestions.values);

    client.close().await;
    Ok(())
}
