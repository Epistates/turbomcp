use sdk::prelude::*;

#[derive(Clone)]
pub struct Renamed;

#[server(name = "renamed", version = "1")]
impl Renamed {
    #[tool]
    async fn echo(&self, value: String) -> McpResult<String> {
        Ok(value)
    }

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
