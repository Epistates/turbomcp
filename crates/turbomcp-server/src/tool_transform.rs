//! [`ToolTransform`]: change what a set of tools looks like to clients, and
//! the calls that reach them, in one place.
//!
//! A tool's definition is read on two paths: listed in `tools/list`, and
//! looked up by name when `tools/call` arrives, to validate the arguments
//! against its `inputSchema` before anything runs. Anything that amends the
//! definition has to amend both, or a client is shown an argument the server
//! then rejects. A list interceptor can't (it shapes only the listing, by
//! design: see [`crate::intercept`]). A transform is applied on both paths,
//! so they cannot disagree, and it gets each call before the tool's handler
//! does, to take back out whatever the definition added.
//!
//! Install one with [`ServerBuilder::with_tool_transform`](crate::ServerBuilder::with_tool_transform).
//! On a [`Composite`](crate::Composite)'s own builder it reaches every tool of
//! every mount, under the names the composite serves them by. On a mounted
//! server's builder it reaches only that server's tools, under their own
//! names.
//!
//! ```
//! use std::sync::Arc;
//! use serde_json::{Value, json};
//! use turbomcp_server::{CallToolContext, McpResult, ToolTransform, neutral};
//!
//! /// Which workspace a call runs in, for the tools to read.
//! #[derive(Clone)]
//! struct Workspace(String);
//!
//! /// Every tool takes an optional `workspace` argument, which the handlers
//! /// never see as an argument: it arrives as `ctx.base.extensions`.
//! struct WorkspaceArgument;
//!
//! impl ToolTransform for WorkspaceArgument {
//!     fn define(&self, tool: &mut neutral::Tool) {
//!         let Some(schema) = tool.input_schema.as_object_mut() else {
//!             return;
//!         };
//!         if let Some(properties) = schema
//!             .entry("properties")
//!             .or_insert_with(|| json!({}))
//!             .as_object_mut()
//!         {
//!             properties.insert(
//!                 "workspace".into(),
//!                 json!({ "type": "string", "description": "Workspace to run in." }),
//!             );
//!         }
//!     }
//!
//!     fn call(
//!         &self,
//!         ctx: &mut CallToolContext,
//!         params: &mut neutral::CallToolParams,
//!     ) -> McpResult<()> {
//!         if let Some(Value::String(name)) = params.arguments.remove("workspace") {
//!             ctx.base.extensions.insert(Workspace(name));
//!         }
//!         Ok(())
//!     }
//! }
//! # fn install(builder: turbomcp_server::ServerBuilder<impl turbomcp_server::McpServerCore>) {
//! let builder = builder.with_tool_transform(Arc::new(WorkspaceArgument));
//! # }
//! ```

use turbomcp_core::McpResult;
use turbomcp_protocol::neutral;

use crate::context::CallToolContext;

/// Amends tool definitions and the calls made to them. See the
/// [module docs](self).
///
/// Both methods default to changing nothing, so a transform implements only
/// what it needs: [`define`](Self::define) alone to trim what clients are
/// shown, both to add an argument the handlers don't take.
pub trait ToolTransform: Send + Sync + 'static {
    /// Amend `tool` as clients see it: in every listing, and in the lookup
    /// `tools/call` validates arguments against, so a call is checked against
    /// exactly the schema its caller was shown.
    ///
    /// Decide by what the tool is (its name, its `_meta`, its schema), not
    /// by who is asking: the result is kept per definition and reused across
    /// requests. To show different callers different tools, use a
    /// [`VisibilityPolicy`](crate::VisibilityPolicy).
    ///
    /// The name can't be changed here: calls find a tool by the name it was
    /// listed under, so a renamed tool would be listed and then unknown. A
    /// change to `name` is put back. To rename a server's tools, mount it
    /// under a prefix.
    fn define(&self, tool: &mut neutral::Tool) {
        let _ = tool;
    }

    /// Amend a call before its tool's handler sees it: after the arguments
    /// were validated against the definition [`define`](Self::define) made,
    /// so this is where an argument it added is taken back out (and, if the
    /// handler needs it, put in `ctx.base.extensions`).
    ///
    /// Called for every call to a tool this transform's server serves,
    /// whether or not `define` changed that tool: `params.name` says which
    /// tool it is.
    ///
    /// # Errors
    /// An error answers the call as the tool's own would: a tool error the
    /// model reads, unless it says the call could not be made at all (see
    /// [`IntoCallToolResult`](crate::IntoCallToolResult) for `McpResult`).
    fn call(
        &self,
        ctx: &mut CallToolContext,
        params: &mut neutral::CallToolParams,
    ) -> McpResult<()> {
        let _ = (ctx, params);
        Ok(())
    }
}

/// `tool` as `transforms` define it, in the order they were added, keeping
/// its name.
pub(crate) fn define_all(
    transforms: &[std::sync::Arc<dyn ToolTransform>],
    tool: &mut neutral::Tool,
) {
    for transform in transforms {
        let name = tool.name.clone();
        transform.define(tool);
        if tool.name != name {
            tracing::warn!(
                tool = %name,
                renamed_to = %tool.name,
                "a ToolTransform renamed a tool; the rename is ignored, since calls find a \
                 tool by its listed name (mount the server under a prefix to rename)"
            );
            tool.name = name;
        }
    }
}
