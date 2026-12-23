use sdk::prelude::*;

#[derive(sdk::serde::Serialize, sdk::schemars::JsonSchema)]
#[serde(crate = "sdk::serde")]
#[schemars(crate = "sdk::schemars")]
struct Stats {
    count: u64,
}

#[derive(Clone)]
pub struct Renamed;

#[server(name = "renamed", version = "1")]
impl Renamed {
    #[tool]
    async fn echo(&self, #[mcp_header] value: String) -> McpResult<String> {
        Ok(value)
    }

    #[tool]
    async fn stats(&self) -> Json<Stats> {
        Json(Stats { count: 3 })
    }

    #[completion]
    async fn complete(
        &self,
        params: neutral::CompleteParams,
    ) -> McpResult<neutral::CompleteResult> {
        Ok(neutral::CompleteResult::new(vec![params.argument.value]))
    }

    #[on_initialize]
    async fn admit(&self, _ctx: &InitializeContext) -> McpResult<()> {
        Ok(())
    }

    #[on_cancelled]
    fn note(&self, _ctx: &CancelledContext, _id: &RequestId, _reason: Option<&str>) {}

    #[resource("config://renamed")]
    async fn cfg(&self) -> McpResult<String> {
        Ok("{}".into())
    }

    #[prompt]
    async fn greet(&self, who: String) -> McpResult<String> {
        Ok(format!("hi {who}"))
    }
}

#[derive(Clone)]
pub struct ExplicitCrate;

#[server(crate = sdk, name = "explicit-crate", version = "1")]
impl ExplicitCrate {
    #[tool]
    async fn ping(&self) -> String {
        "pong".into()
    }
}
