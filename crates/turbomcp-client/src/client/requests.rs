//! Awaitable request builders.
//!
//! Each builder carries its method's arguments plus a [`CallOptions`] — one
//! option model, not a second one. Awaiting runs the same path the old
//! `*_with` methods did, so argument serialization and option validation are
//! reported by the await, not by a setter.

use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use turbomcp_core::{CancellationToken, LogLevel};
use turbomcp_protocol::neutral;

use super::{Client, tool_arguments};
use crate::{CallOptions, ClientError, ClientResult};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Tool arguments supplied either as a pre-built JSON object (zero-copy) or
/// as any `Serialize` value converted when the request is awaited.
enum CallArguments<A> {
    Map(Map<String, Value>),
    Serialize(A),
}

impl<A: Serialize> CallArguments<A> {
    fn into_map(self) -> ClientResult<Map<String, Value>> {
        match self {
            Self::Map(map) => Ok(map),
            Self::Serialize(value) => tool_arguments(value),
        }
    }
}

macro_rules! option_methods {
    () => {
        /// Set every option from `options` (cloned). Later calls to the
        /// individual setters override it.
        pub fn options(mut self, options: &CallOptions) -> Self {
            self.options = options.clone();
            self
        }

        /// Wait this long for each request of the call.
        pub fn timeout(mut self, timeout: Duration) -> Self {
            self.options = self.options.with_timeout(timeout);
            self
        }

        /// Give up on the whole call after this long, whatever progress
        /// arrives.
        pub fn max_total_timeout(mut self, max: Duration) -> Self {
            self.options = self.options.with_max_total_timeout(max);
            self
        }

        /// Restart the per-request timeout whenever the server reports
        /// progress.
        pub fn reset_timeout_on_progress(mut self, reset: bool) -> Self {
            self.options = self.options.with_reset_timeout_on_progress(reset);
            self
        }

        /// Ask for progress and route each update to `callback`.
        pub fn on_progress(
            mut self,
            callback: impl Fn(neutral::Progress) + Send + Sync + 'static,
        ) -> Self {
            self.options = self.options.on_progress(callback);
            self
        }

        /// Add one `_meta` entry (trace context, or a key of your own).
        pub fn meta(mut self, key: impl Into<String>, value: Value) -> Self {
            self.options = self.options.with_meta(key, value);
            self
        }

        /// Ask for server log messages at `level` for this call.
        pub fn log_level(mut self, level: LogLevel) -> Self {
            self.options = self.options.with_log_level(level);
            self
        }

        /// Abandon the call when `token` fires.
        pub fn cancel(mut self, token: CancellationToken) -> Self {
            self.options = self.options.with_cancellation(token);
            self
        }

        /// Ask for task-augmented execution with an optional retention
        /// window (`tools/call` only).
        pub fn task(mut self, ttl_ms: Option<i64>) -> Self {
            self.options = self.options.with_task(ttl_ms);
            self
        }
    };
}

macro_rules! impl_option_methods {
    ($name:ident) => {
        impl<'a> $name<'a> {
            option_methods!();
        }
    };
    ($name:ident<$($generic:ident),+>) => {
        impl<'a, $($generic),+> $name<'a, $($generic),+> {
            option_methods!();
        }
    };
}

/// One page of `tools/list`.
#[must_use = "request builders do nothing until awaited"]
pub struct ListToolsRequest<'a> {
    client: &'a Client,
    cursor: Option<String>,
    options: CallOptions,
    future: Option<BoxFuture<'a, ClientResult<neutral::ListToolsResult>>>,
}

impl<'a> ListToolsRequest<'a> {
    pub(super) fn new(client: &'a Client) -> Self {
        Self {
            client,
            cursor: None,
            options: CallOptions::new(),
            future: None,
        }
    }

    /// Continue from the server's `next_cursor`.
    pub fn cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }

    /// Continue from an optional cursor, as returned by a previous page.
    pub fn cursor_opt(mut self, cursor: Option<impl Into<String>>) -> Self {
        self.cursor = cursor.map(Into::into);
        self
    }
}

impl_option_methods!(ListToolsRequest);

impl<'a> Future for ListToolsRequest<'a> {
    type Output = ClientResult<neutral::ListToolsResult>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.future.is_none() {
            let client = this.client;
            let cursor = this.cursor.take();
            let options = std::mem::take(&mut this.options);
            this.future = Some(Box::pin(async move {
                client
                    .run(&options, async {
                        let per = client.prepare(&options)?;
                        client.list_tools_inner(cursor.as_deref(), Some(&per)).await
                    })
                    .await
            }));
        }
        this.future
            .as_mut()
            .expect("future initialized")
            .as_mut()
            .poll(cx)
    }
}

/// A `tools/call`, with the arguments still to be supplied or replaced.
#[must_use = "request builders do nothing until awaited"]
pub struct CallToolRequest<'a, A = ()> {
    client: &'a Client,
    name: String,
    arguments: Option<CallArguments<A>>,
    options: CallOptions,
    future: Option<BoxFuture<'a, ClientResult<neutral::CallToolResult>>>,
}

impl<'a> CallToolRequest<'a, ()> {
    pub(super) fn new(client: &'a Client, name: String) -> Self {
        Self {
            client,
            name,
            arguments: Some(CallArguments::Map(Map::new())),
            options: CallOptions::new(),
            future: None,
        }
    }
}

impl<'a, A> CallToolRequest<'a, A> {
    /// Supply (or replace) the tool arguments. They are serialized when the
    /// request is awaited, so a value that isn't a JSON object reports
    /// [`ClientError::InvalidArguments`] there.
    pub fn arguments<B>(self, arguments: B) -> CallToolRequest<'a, B> {
        CallToolRequest {
            client: self.client,
            name: self.name,
            arguments: Some(CallArguments::Serialize(arguments)),
            options: self.options,
            future: self.future,
        }
    }

    /// Supply (or replace) the tool arguments directly as a JSON object map,
    /// avoiding `serde_json::to_value` serialization and cloning.
    pub fn arguments_map(self, arguments: Map<String, Value>) -> CallToolRequest<'a, ()> {
        CallToolRequest {
            client: self.client,
            name: self.name,
            arguments: Some(CallArguments::Map(arguments)),
            options: self.options,
            future: self.future,
        }
    }
}

impl_option_methods!(CallToolRequest<A>);

impl<A> Unpin for CallToolRequest<'_, A> {}

impl<'a, A> Future for CallToolRequest<'a, A>
where
    A: Serialize + Send + 'a,
{
    type Output = ClientResult<neutral::CallToolResult>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.future.is_none() {
            let client = this.client;
            let name = std::mem::take(&mut this.name);
            let arguments = this
                .arguments
                .take()
                .expect("arguments set at construction");
            let options = std::mem::take(&mut this.options);
            this.future = Some(Box::pin(async move {
                let arguments = arguments.into_map()?;
                client
                    .run(&options, client.call_tool_inner(&name, arguments, &options))
                    .await
            }));
        }
        this.future
            .as_mut()
            .expect("future initialized")
            .as_mut()
            .poll(cx)
    }
}

/// A typed `tools/call`: decodes `structuredContent` as `T`.
#[must_use = "request builders do nothing until awaited"]
pub struct CallToolAsRequest<'a, T, A = ()> {
    client: &'a Client,
    name: String,
    arguments: Option<CallArguments<A>>,
    options: CallOptions,
    typed: PhantomData<fn() -> T>,
    future: Option<BoxFuture<'a, ClientResult<T>>>,
}

impl<'a, T> CallToolAsRequest<'a, T, ()> {
    pub(super) fn new(client: &'a Client, name: String) -> Self {
        Self {
            client,
            name,
            arguments: Some(CallArguments::Map(Map::new())),
            options: CallOptions::new(),
            typed: PhantomData,
            future: None,
        }
    }
}

impl<'a, T, A> CallToolAsRequest<'a, T, A> {
    /// Supply (or replace) the tool arguments.
    pub fn arguments<B>(self, arguments: B) -> CallToolAsRequest<'a, T, B> {
        CallToolAsRequest {
            client: self.client,
            name: self.name,
            arguments: Some(CallArguments::Serialize(arguments)),
            options: self.options,
            typed: PhantomData,
            future: self.future,
        }
    }

    /// Supply (or replace) the tool arguments directly as a JSON object map,
    /// avoiding `serde_json::to_value` serialization and cloning.
    pub fn arguments_map(self, arguments: Map<String, Value>) -> CallToolAsRequest<'a, T, ()> {
        CallToolAsRequest {
            client: self.client,
            name: self.name,
            arguments: Some(CallArguments::Map(arguments)),
            options: self.options,
            typed: PhantomData,
            future: self.future,
        }
    }
}

impl_option_methods!(CallToolAsRequest<T, A>);

impl<T, A> Unpin for CallToolAsRequest<'_, T, A> {}

impl<'a, T, A> Future for CallToolAsRequest<'a, T, A>
where
    T: DeserializeOwned + Send + 'a,
    A: Serialize + Send + 'a,
{
    type Output = ClientResult<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.future.is_none() {
            let client = this.client;
            let name = std::mem::take(&mut this.name);
            let arguments = this
                .arguments
                .take()
                .expect("arguments set at construction");
            let options = std::mem::take(&mut this.options);
            this.future = Some(Box::pin(async move {
                let arguments = arguments.into_map()?;
                let result = client
                    .run(&options, client.call_tool_inner(&name, arguments, &options))
                    .await?;
                if result.is_error {
                    return Err(ClientError::ToolError {
                        tool: name,
                        result: Box::new(result),
                    });
                }
                match result.structured::<T>() {
                    Ok(Some(value)) => Ok(value),
                    Ok(None) => Err(ClientError::Decode(format!(
                        "tool `{name}` returned no structuredContent"
                    ))),
                    Err(e) => Err(ClientError::Decode(format!(
                        "tool `{name}`'s structuredContent: {e}"
                    ))),
                }
            }));
        }
        this.future
            .as_mut()
            .expect("future initialized")
            .as_mut()
            .poll(cx)
    }
}

/// One page of `resources/list`.
#[must_use = "request builders do nothing until awaited"]
pub struct ListResourcesRequest<'a> {
    client: &'a Client,
    cursor: Option<String>,
    options: CallOptions,
    future: Option<BoxFuture<'a, ClientResult<neutral::ListResourcesResult>>>,
}

impl<'a> ListResourcesRequest<'a> {
    pub(super) fn new(client: &'a Client) -> Self {
        Self {
            client,
            cursor: None,
            options: CallOptions::new(),
            future: None,
        }
    }

    /// Continue from the server's `next_cursor`.
    pub fn cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }

    /// Continue from an optional cursor, as returned by a previous page.
    pub fn cursor_opt(mut self, cursor: Option<impl Into<String>>) -> Self {
        self.cursor = cursor.map(Into::into);
        self
    }
}

impl_option_methods!(ListResourcesRequest);

impl<'a> Future for ListResourcesRequest<'a> {
    type Output = ClientResult<neutral::ListResourcesResult>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.future.is_none() {
            let client = this.client;
            let cursor = this.cursor.take();
            let options = std::mem::take(&mut this.options);
            this.future = Some(Box::pin(async move {
                client
                    .run(&options, async {
                        let per = client.prepare(&options)?;
                        client
                            .list_resources_inner(cursor.as_deref(), Some(&per))
                            .await
                    })
                    .await
            }));
        }
        this.future
            .as_mut()
            .expect("future initialized")
            .as_mut()
            .poll(cx)
    }
}

/// A `resources/read`.
#[must_use = "request builders do nothing until awaited"]
pub struct ReadResourceRequest<'a> {
    client: &'a Client,
    uri: String,
    options: CallOptions,
    future: Option<BoxFuture<'a, ClientResult<neutral::ReadResourceResult>>>,
}

impl<'a> ReadResourceRequest<'a> {
    pub(super) fn new(client: &'a Client, uri: String) -> Self {
        Self {
            client,
            uri,
            options: CallOptions::new(),
            future: None,
        }
    }
}

impl_option_methods!(ReadResourceRequest);

impl<'a> Future for ReadResourceRequest<'a> {
    type Output = ClientResult<neutral::ReadResourceResult>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.future.is_none() {
            let client = this.client;
            let uri = std::mem::take(&mut this.uri);
            let options = std::mem::take(&mut this.options);
            this.future = Some(Box::pin(async move {
                client
                    .run(&options, client.read_resource_inner(uri, &options))
                    .await
            }));
        }
        this.future
            .as_mut()
            .expect("future initialized")
            .as_mut()
            .poll(cx)
    }
}

/// One page of `resources/templates/list`.
#[must_use = "request builders do nothing until awaited"]
pub struct ListResourceTemplatesRequest<'a> {
    client: &'a Client,
    cursor: Option<String>,
    options: CallOptions,
    future: Option<BoxFuture<'a, ClientResult<neutral::ListResourceTemplatesResult>>>,
}

impl<'a> ListResourceTemplatesRequest<'a> {
    pub(super) fn new(client: &'a Client) -> Self {
        Self {
            client,
            cursor: None,
            options: CallOptions::new(),
            future: None,
        }
    }

    /// Continue from the server's `next_cursor`.
    pub fn cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }

    /// Continue from an optional cursor, as returned by a previous page.
    pub fn cursor_opt(mut self, cursor: Option<impl Into<String>>) -> Self {
        self.cursor = cursor.map(Into::into);
        self
    }
}

impl_option_methods!(ListResourceTemplatesRequest);

impl<'a> Future for ListResourceTemplatesRequest<'a> {
    type Output = ClientResult<neutral::ListResourceTemplatesResult>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.future.is_none() {
            let client = this.client;
            let cursor = this.cursor.take();
            let options = std::mem::take(&mut this.options);
            this.future = Some(Box::pin(async move {
                client
                    .run(&options, async {
                        let per = client.prepare(&options)?;
                        client
                            .list_resource_templates_inner(cursor.as_deref(), Some(&per))
                            .await
                    })
                    .await
            }));
        }
        this.future
            .as_mut()
            .expect("future initialized")
            .as_mut()
            .poll(cx)
    }
}

/// One page of `prompts/list`.
#[must_use = "request builders do nothing until awaited"]
pub struct ListPromptsRequest<'a> {
    client: &'a Client,
    cursor: Option<String>,
    options: CallOptions,
    future: Option<BoxFuture<'a, ClientResult<neutral::ListPromptsResult>>>,
}

impl<'a> ListPromptsRequest<'a> {
    pub(super) fn new(client: &'a Client) -> Self {
        Self {
            client,
            cursor: None,
            options: CallOptions::new(),
            future: None,
        }
    }

    /// Continue from the server's `next_cursor`.
    pub fn cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }

    /// Continue from an optional cursor, as returned by a previous page.
    pub fn cursor_opt(mut self, cursor: Option<impl Into<String>>) -> Self {
        self.cursor = cursor.map(Into::into);
        self
    }
}

impl_option_methods!(ListPromptsRequest);

impl<'a> Future for ListPromptsRequest<'a> {
    type Output = ClientResult<neutral::ListPromptsResult>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.future.is_none() {
            let client = this.client;
            let cursor = this.cursor.take();
            let options = std::mem::take(&mut this.options);
            this.future = Some(Box::pin(async move {
                client
                    .run(&options, async {
                        let per = client.prepare(&options)?;
                        client
                            .list_prompts_inner(cursor.as_deref(), Some(&per))
                            .await
                    })
                    .await
            }));
        }
        this.future
            .as_mut()
            .expect("future initialized")
            .as_mut()
            .poll(cx)
    }
}

/// A `prompts/get`, with string arguments.
#[must_use = "request builders do nothing until awaited"]
pub struct GetPromptRequest<'a> {
    client: &'a Client,
    name: String,
    arguments: std::collections::BTreeMap<String, String>,
    options: CallOptions,
    future: Option<BoxFuture<'a, ClientResult<neutral::GetPromptResult>>>,
}

impl<'a> GetPromptRequest<'a> {
    pub(super) fn new(client: &'a Client, name: String) -> Self {
        Self {
            client,
            name,
            arguments: std::collections::BTreeMap::new(),
            options: CallOptions::new(),
            future: None,
        }
    }

    /// Supply (or replace) the prompt arguments.
    pub fn arguments(mut self, arguments: std::collections::BTreeMap<String, String>) -> Self {
        self.arguments = arguments;
        self
    }
}

impl_option_methods!(GetPromptRequest);

impl<'a> Future for GetPromptRequest<'a> {
    type Output = ClientResult<neutral::GetPromptResult>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.future.is_none() {
            let client = this.client;
            let name = std::mem::take(&mut this.name);
            let arguments = std::mem::take(&mut this.arguments);
            let options = std::mem::take(&mut this.options);
            this.future = Some(Box::pin(async move {
                client
                    .run(&options, client.get_prompt_inner(name, arguments, &options))
                    .await
            }));
        }
        this.future
            .as_mut()
            .expect("future initialized")
            .as_mut()
            .poll(cx)
    }
}

/// A `completion/complete`.
#[must_use = "request builders do nothing until awaited"]
pub struct CompleteRequest<'a> {
    client: &'a Client,
    params: Option<neutral::CompleteParams>,
    options: CallOptions,
    future: Option<BoxFuture<'a, ClientResult<neutral::CompleteResult>>>,
}

impl<'a> CompleteRequest<'a> {
    pub(super) fn new(client: &'a Client, params: neutral::CompleteParams) -> Self {
        Self {
            client,
            params: Some(params),
            options: CallOptions::new(),
            future: None,
        }
    }
}

impl_option_methods!(CompleteRequest);

impl<'a> Future for CompleteRequest<'a> {
    type Output = ClientResult<neutral::CompleteResult>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.future.is_none() {
            let client = this.client;
            let params = this.params.take().expect("params set at construction");
            let options = std::mem::take(&mut this.options);
            this.future = Some(Box::pin(async move {
                client
                    .run(&options, async {
                        let per = client.prepare(&options)?;
                        client.complete_inner(params, Some(&per)).await
                    })
                    .await
            }));
        }
        this.future
            .as_mut()
            .expect("future initialized")
            .as_mut()
            .poll(cx)
    }
}
