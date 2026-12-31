//! Integration tests for `#[server]` / `#[tool]` macro capabilities:
//! conditional capability gating, app-only visibility without `ui`, and `boxed`.

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use turbomcp::prelude::*;
use turbomcp::{ListToolsContext, McpServerCore, MethodRouter, WithTools};

fn poll_ready<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("expected test future to complete immediately"),
    }
}

#[derive(Clone)]
struct AllDisabled;

#[server(name = "all-disabled", version = "1.0.0")]
impl AllDisabled {
    #[cfg(any())]
    #[tool]
    async fn disabled_tool(&self) -> String {
        "never".to_owned()
    }

    #[cfg(any())]
    #[resource("note://disabled")]
    async fn disabled_resource(&self) -> String {
        "never".to_owned()
    }

    #[cfg(any())]
    #[prompt]
    async fn disabled_prompt(&self) -> String {
        "never".to_owned()
    }
}

#[derive(Clone)]
struct MixedCfg;

#[server(name = "mixed-cfg", version = "1.0.0")]
impl MixedCfg {
    #[cfg(any())]
    #[tool]
    async fn disabled_tool(&self) -> String {
        "never".to_owned()
    }

    #[cfg(test)]
    #[tool]
    async fn enabled_tool(&self) -> String {
        "active".to_owned()
    }
}

#[test]
fn cfg_disabled_routes_do_not_advertise_empty_capabilities() {
    let router = AllDisabled.register(MethodRouter::new());
    assert!(
        !router.has_tools(),
        "all #[tool] methods are compiled out; tools capability must stay off"
    );
    assert!(
        !router.has_resources(),
        "all #[resource] methods are compiled out; resources capability must stay off"
    );
    assert!(
        !router.has_prompts(),
        "all #[prompt] methods are compiled out; prompts capability must stay off"
    );

    let mixed = MixedCfg.register(MethodRouter::new());
    assert!(
        mixed.has_tools(),
        "at least one #[cfg]-gated tool is active, so tools capability must be registered"
    );
}

#[derive(Clone)]
struct AppAndBoxed;

async fn with_ref_helper<F>(value: &str, f: F) -> String
where
    F: for<'a> AsyncFn(&'a str) -> String + Send,
{
    f(value).await
}

#[server(name = "app-and-boxed", version = "1.0.0")]
impl AppAndBoxed {
    #[tool(visibility(app))]
    async fn app_helper(&self, x: i64) -> String {
        format!("helper:{x}")
    }

    #[tool(ui = "ui://widget/panel", visibility(model, app))]
    async fn panel(&self) -> String {
        "panel".to_owned()
    }

    #[tool(boxed)]
    async fn boxed_tool(&self, ctx: &CallToolContext, name: String) -> McpResult<String> {
        let _ = &ctx.base;
        let out = with_ref_helper(&name, async |s: &str| format!("boxed:{s}")).await;
        Ok(out)
    }
}

#[test]
fn visibility_without_ui_emits_ui_visibility_meta() {
    let list_ctx = ListToolsContext::new(turbomcp::RequestContext::test_default());
    let listed =
        poll_ready(AppAndBoxed.list_tools(&list_ctx, turbomcp::neutral::ListParams::new()))
            .expect("list_tools succeeds");

    let helper = listed
        .tools
        .iter()
        .find(|t| t.name == "app_helper")
        .expect("app_helper listed");
    assert_eq!(
        helper.meta.get("ui"),
        Some(&turbomcp::__macros::serde_json::json!({
            "visibility": ["app"]
        }))
    );

    let panel = listed
        .tools
        .iter()
        .find(|t| t.name == "panel")
        .expect("panel listed");
    assert_eq!(
        panel.meta.get("ui"),
        Some(&turbomcp::__macros::serde_json::json!({
            "resourceUri": "ui://widget/panel",
            "visibility": ["model", "app"]
        }))
    );
}

#[test]
fn boxed_tool_compiles_and_executes() {
    let call_ctx = CallToolContext::new(turbomcp::RequestContext::test_default());
    let mut args = turbomcp::__macros::serde_json::Map::new();
    args.insert(
        "name".to_owned(),
        turbomcp::__macros::serde_json::Value::String("alice".to_owned()),
    );
    let result = poll_ready(AppAndBoxed.call_tool(
        &call_ctx,
        turbomcp::neutral::CallToolParams::new("boxed_tool", args),
    ))
    .expect("boxed_tool succeeds");
    assert!(!result.is_error);
    match result.content.as_slice() {
        [turbomcp::neutral::Content::Text { text, .. }] => assert_eq!(text, "boxed:alice"),
        other => panic!("unexpected content: {other:?}"),
    }
}
