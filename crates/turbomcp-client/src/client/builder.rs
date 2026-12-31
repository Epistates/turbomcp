use super::*;

/// How a [`Client`] decides which protocol version to speak.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectMode {
    /// Probe the stateless (`server/discover`) path first, and fall back to
    /// the stateful `initialize` handshake when the server doesn't speak it:
    /// any error that is not a recognized modern one, or no answer within a
    /// few seconds (2026-07-28 stdio/HTTP §Backward Compatibility). The
    /// default.
    #[default]
    Auto,
    /// Force the stateless path: `server/discover`, then per-request
    /// versions (`2026-07-28`).
    Stateless,
    /// Force the stateful handshake: `initialize` + `notifications/initialized`
    /// (`2025-11-25`, or `2025-06-18` when that is all the server speaks).
    Stateful,
}

/// Builds a [`Client`]: identity, advertised capabilities, connect mode, and
/// timeout, then [`connect`](ClientBuilder::connect)s over a transport.
#[derive(Clone)]
pub struct ClientBuilder {
    client_info: Implementation,
    experimental: Option<Map<String, Value>>,
    extensions: Option<Map<String, Value>>,
    connect_mode: ConnectMode,
    request_timeout: Duration,
    input_timeout: Duration,
    handler: ClientHandlers,
    response_cache: bool,
    cache_config: crate::CacheConfig,
    lenient_lists: bool,
    lenient_tool_results: bool,
    log_level: Option<LogLevel>,
    observer: Option<Arc<dyn crate::RequestObserver>>,
}

impl fmt::Debug for ClientBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientBuilder")
            .field("client_info", &self.client_info)
            .field("capabilities", &self.capabilities())
            .field("connect_mode", &self.connect_mode)
            .field("request_timeout", &self.request_timeout)
            // Handlers are user trait objects; which features are served is
            // the part that explains behaviour.
            .field("handler", &self.handler)
            .field("response_cache", &self.response_cache)
            .field("cache_config", &self.cache_config)
            .field("lenient_lists", &self.lenient_lists)
            .field("lenient_tool_results", &self.lenient_tool_results)
            .field("log_level", &self.log_level)
            .field("observer", &self.observer.is_some())
            .finish()
    }
}

impl ClientBuilder {
    /// Start a builder for a client identifying as `name`/`version`.
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            client_info: Implementation::new(name, version),
            experimental: None,
            extensions: None,
            connect_mode: ConnectMode::Auto,
            request_timeout: crate::connection::DEFAULT_REQUEST_TIMEOUT,
            input_timeout: crate::connection::DEFAULT_INPUT_TIMEOUT,
            handler: ClientHandlers::default(),
            response_cache: true,
            cache_config: crate::CacheConfig::default(),
            lenient_lists: false,
            lenient_tool_results: false,
            log_level: None,
            observer: None,
        }
    }

    /// What this client advertises, derived from its registered handlers.
    #[must_use]
    pub fn capabilities(&self) -> neutral::ClientCapabilities {
        let mut caps = self.handler.capabilities();
        caps.experimental = self.experimental.clone();
        caps.extensions = self.extensions.clone();
        caps
    }

    /// Answer `elicitation/create`, declaring `elicitation` (and
    /// `elicitation.url` when the handler says it supports URL mode).
    #[must_use]
    pub fn with_elicitation<H: ElicitationHandler>(mut self, handler: H) -> Self {
        self.handler.elicitation = Some(Arc::new(handler));
        self
    }

    /// Answer `sampling/createMessage`, declaring `sampling` (and whichever of
    /// `context` / `tools` the handler reports).
    #[must_use]
    pub fn with_sampling<H: SamplingHandler>(mut self, handler: H) -> Self {
        self.handler.sampling = Some(Arc::new(handler));
        self
    }

    /// Answer `roots/list`, declaring `roots` (and `roots.listChanged` when the
    /// handler says it emits the notification).
    #[must_use]
    pub fn with_roots<H: RootsHandler>(mut self, handler: H) -> Self {
        self.handler.roots = Some(Arc::new(handler));
        self
    }

    /// Observe server→client notifications. Declares no capability.
    #[must_use]
    pub fn with_notifications<H: NotificationHandler>(mut self, handler: H) -> Self {
        self.handler.notifications = Some(Arc::new(handler));
        self
    }

    /// Add non-standard `experimental` capabilities. The standard ones are
    /// derived from the registered handlers and cannot be set by hand: a
    /// declaration that disagrees with the implementation is a bug neither side
    /// can see, so there is one source for both.
    #[must_use]
    pub fn with_experimental(mut self, experimental: Map<String, Value>) -> Self {
        self.experimental = Some(experimental);
        self
    }

    /// Register the client half of an extension: declared like
    /// [`with_extension`](Self::with_extension), and taught the `resultType`s
    /// and notifications it claims. See [`ClientExtension`](crate::ClientExtension).
    ///
    /// # Panics
    /// When it collides with one already registered (its id, a claimed
    /// `resultType` or notification), or claims a core `resultType` or the
    /// built-in Tasks' `task`. [`try_with_client_extension`](Self::try_with_client_extension)
    /// returns that as an error instead.
    #[must_use]
    pub fn with_client_extension(self, extension: Arc<dyn crate::ClientExtension>) -> Self {
        match self.try_with_client_extension(extension) {
            Ok(builder) => builder,
            Err(e) => panic!("{e}"),
        }
    }

    /// [`with_client_extension`](Self::with_client_extension), refusing a
    /// colliding registration with [`ClientError::Config`] rather than a
    /// panic: for extensions chosen at run time (from configuration).
    ///
    /// # Errors
    /// [`ClientError::Config`] naming the collision.
    pub fn try_with_client_extension(
        mut self,
        extension: Arc<dyn crate::ClientExtension>,
    ) -> ClientResult<Self> {
        if !turbomcp_core::meta::is_prefixed_key(extension.id()) {
            return Err(ClientError::Config(format!(
                "extension id `{}` must follow the `_meta` key naming rules with a prefix \
                 (`com.example/name`)",
                extension.id()
            )));
        }
        if let Some(conflict) =
            crate::extension::registration_conflict(&self.handler.extensions, extension.as_ref())
        {
            return Err(ClientError::Config(conflict));
        }
        self = self.with_extension(extension.id().to_owned(), extension.settings());
        self.handler.extensions.push(extension);
        Ok(self)
    }

    /// Declare participation in an extension (`capabilities.extensions`).
    /// `2026-07-28` carries this natively; `2025-11-25` carries it as an
    /// extension extra for hosts (MCP Apps in particular) that negotiate
    /// extensions there. `2025-06-18` has no extension capability and drops it.
    ///
    /// # Panics
    /// If `id` doesn't follow the `_meta` key naming rules with a prefix
    /// (`com.example/name`), which extension identifiers MUST; the server
    /// side refuses such an id the same way.
    #[must_use]
    pub fn with_extension(mut self, id: impl Into<String>, value: Value) -> Self {
        let id = id.into();
        assert!(
            turbomcp_core::meta::is_prefixed_key(&id),
            "extension id `{id}` must follow the `_meta` key naming rules with a prefix \
             (`com.example/name`): extension identifiers MUST"
        );
        self.extensions
            .get_or_insert_with(Map::new)
            .insert(id, value);
        self
    }

    /// Declare the Tasks extension (`io.modelcontextprotocol/tasks`, SEP-2663),
    /// so a `2026-07-28` server may answer a long `tools/call` with a task
    /// for [`call_tool_detached`](Client::call_tool_detached) to follow. On
    /// `2025-11-25`, where Tasks are core, nothing needs declaring.
    #[must_use]
    pub fn with_tasks(self) -> Self {
        self.with_extension(TASKS_EXTENSION, json!({}))
    }

    /// Choose the connect mode (default [`ConnectMode::Auto`]).
    #[must_use]
    pub fn with_connect_mode(mut self, mode: ConnectMode) -> Self {
        self.connect_mode = mode;
        self
    }

    /// Set the per-request timeout (default 60s).
    ///
    /// Elapsing cancels the request on the server as well as failing it here,
    /// so a handler stops working rather than finishing an answer no one will
    /// read. Dropping a call's future does the same, which makes racing one
    /// against your own deadline safe. The transport decides the mechanism:
    /// `notifications/cancelled` on stdio and WebSocket, closing the request's
    /// response stream on HTTP.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// Describe this client beyond the name and version [`new`](Self::new)
    /// took: a title, description, website, icons. Sent as `clientInfo`
    /// (`initialize`, or `_meta` on `2026-07-28`); the step-down to
    /// `2025-06-18` drops what that revision lacks.
    ///
    /// ```
    /// # use turbomcp_client::ClientBuilder;
    /// # use turbomcp_core::Implementation;
    /// let builder = ClientBuilder::new("acme-agent", "2.1.0").with_client_info(
    ///     Implementation::new("acme-agent", "2.1.0")
    ///         .with_title("Acme Agent")
    ///         .with_website_url("https://acme.example"),
    /// );
    /// ```
    #[must_use]
    pub fn with_client_info(mut self, info: Implementation) -> Self {
        self.client_info = info;
        self
    }

    /// The longest a request's timeout stays stopped while this client
    /// answers a server request that belongs to it (an elicitation a person
    /// is reading, say; default 10 minutes). Past it the request times out
    /// as usual: an unanswered prompt can't hold a call forever.
    ///
    /// It also bounds each handler: one that hasn't answered a server
    /// request in this time is cancelled
    /// ([`HandlerContext::cancellation`](crate::HandlerContext::cancellation)),
    /// and the server gets a `-32603` error.
    #[must_use]
    pub fn with_input_timeout(mut self, timeout: Duration) -> Self {
        self.input_timeout = timeout;
        self
    }

    /// Enable or disable the SEP-2549 response cache. Enabled by default
    /// with the `cache` feature and inert without it.
    ///
    /// Tool, prompt, resource and resource template lists and resource reads
    /// are eligible when the server supplies a positive `ttlMs`. Transports
    /// that can change principals cache only explicit `public` results.
    /// List change and resource update notifications invalidate entries early.
    ///
    /// Entries expire within one hour. The cache budget is approximately
    /// 64 MiB across parsed values and their keys, including cursors and URIs.
    #[must_use]
    pub fn with_response_cache(mut self, enabled: bool) -> Self {
        self.response_cache = enabled;
        self
    }

    /// Enable and configure the SEP-2549 response cache (byte budget, maximum
    /// TTL cap, and optional `serve_stale_on_error` fallback for transient
    /// transport/timeout/5xx failures). Inert when the `cache` feature is
    /// disabled.
    #[must_use]
    pub fn with_cache_config(mut self, config: crate::CacheConfig) -> Self {
        self.response_cache = true;
        self.cache_config = config;
        self
    }

    /// Skip a list item this client can't decode instead of failing the
    /// whole list (default: off).
    ///
    /// Strict is the default, as in every other SDK: a server that sends a
    /// malformed tool is broken, and the error names the item
    /// (`tools[37]: …`). A gateway relaying many upstreams wants the rest of
    /// a catalogue rather than none of it; with this on, each item that
    /// doesn't decode is left out of the `tools/list`, `resources/list`,
    /// `resources/templates/list` or `prompts/list` result and logged at
    /// `warn` with its index and the reason. A failure that isn't one item's
    /// still fails the call.
    #[must_use]
    pub fn with_lenient_lists(mut self, enabled: bool) -> Self {
        self.lenient_lists = enabled;
        self
    }

    /// Leave out a content block of a tool result that this client can't
    /// decode instead of failing the call (default: off).
    ///
    /// Strict is the default, as for lists: a server that sends an image
    /// without its `mimeType`, or a block of a type this client doesn't
    /// know, is broken. A gateway relays tools that work from hosts that
    /// don't check, and wants the rest of such a result rather than none of
    /// it; with this on, each block of `content` that doesn't decode is left
    /// out and logged at `warn` with its index and the reason. A result
    /// whose fault isn't one block's still fails the call.
    #[must_use]
    pub fn with_lenient_tool_results(mut self, enabled: bool) -> Self {
        self.lenient_tool_results = enabled;
        self
    }

    /// Watch every request and notification this client sends, and every
    /// one the server sends it, with `observer`: client-side tracing and
    /// metrics (`turbomcp_telemetry::ClientTelemetry`), or your own logging.
    /// It may add `_meta` entries (trace context) to each message the client
    /// sends; see [`RequestObserver`](crate::RequestObserver).
    #[must_use]
    pub fn with_observer(mut self, observer: Arc<dyn crate::RequestObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Ask the server for `notifications/message` at `level` and above, on
    /// whichever revision gets negotiated.
    ///
    /// A server sends no log messages until a client opts in, and the two
    /// wires opt in differently: `2026-07-28` carries the level in every
    /// request's `_meta` ("If absent, the server MUST NOT send any
    /// `notifications/message` notifications for this request"), while
    /// `2025-11-25` has the session-wide `logging/setLevel`, which the
    /// handshake sends when the server declared `logging`. Messages arrive
    /// at [`NotificationHandler::on_notification`]. Logging is deprecated as
    /// of `2026-07-28` (SEP-2577) but remains in the spec.
    ///
    /// A server that refuses `logging/setLevel` is connected to anyway,
    /// without log messages, and the refusal is logged at `warn`.
    #[must_use]
    pub fn with_log_level(mut self, level: LogLevel) -> Self {
        self.log_level = Some(level);
        self
    }

    /// Spawn the connection over `transport`, run the handshake, and return a
    /// ready [`Client`].
    ///
    /// # Errors
    /// [`ClientError::VersionNegotiation`] if no supported version could be
    /// negotiated, or the underlying connection/handshake failure.
    pub async fn connect<T>(self, transport: T) -> ClientResult<Client>
    where
        T: Transport,
    {
        self.connect_inner(transport, None).await
    }

    /// Spawn the connection over a [`ClientTransport`](crate::ClientTransport),
    /// enabling its [`DirectRequest`](crate::DirectRequest) fast path when
    /// provided, run the handshake, and return a ready [`Client`].
    ///
    /// # Errors
    /// As [`connect`](Self::connect).
    pub async fn connect_direct<T>(self, transport: T) -> ClientResult<Client>
    where
        T: crate::ClientTransport,
    {
        let direct = transport.direct_requester();
        self.connect_inner(transport, direct).await
    }

    /// Spawn the connection over `transport` with an explicit
    /// [`DirectRequest`](crate::DirectRequest) executor bypassing the actor
    /// loop for concurrent RPCs, run the handshake, and return a ready
    /// [`Client`].
    ///
    /// # Errors
    /// As [`connect`](Self::connect).
    pub async fn connect_with_direct<T>(
        self,
        transport: T,
        direct: Arc<dyn crate::DirectRequest>,
    ) -> ClientResult<Client>
    where
        T: Transport,
    {
        self.connect_inner(transport, Some(direct)).await
    }

    async fn connect_inner<T>(
        self,
        transport: T,
        direct: Option<Arc<dyn crate::DirectRequest>>,
    ) -> ClientResult<Client>
    where
        T: Transport,
    {
        let cache = self.response_cache.then(|| {
            Arc::new(ResponseCache::with_config(
                !transport.capabilities().single_principal,
                self.cache_config.clone(),
            ))
        });
        let conn = Connection::connect_with_cache(
            transport,
            (self.request_timeout, self.input_timeout),
            self.handler.clone(),
            cache.clone(),
            self.observer.clone(),
            direct,
        );
        self.handshake(conn, cache).await
    }

    /// Drive the handshake per the configured mode, returning a [`Client`].
    pub(super) async fn handshake(
        self,
        conn: Connection,
        cache: Option<Arc<ResponseCache>>,
    ) -> ClientResult<Client> {
        let outcome = match self.connect_mode {
            ConnectMode::Stateless => self.modern_handshake(&conn).await?,
            ConnectMode::Stateful => self.legacy_handshake(&conn).await?,
            ConnectMode::Auto => match self.probe(&conn).await? {
                Some(modern) => modern,
                None => self.legacy_handshake(&conn).await?,
            },
        };

        // The actor spawns before the handshake, so it learns the revision
        // here. It shapes the *replies* to server→client requests, which differ
        // between wires.
        conn.set_negotiated_version(outcome.version.clone());

        // Precompute the modern `_meta` envelope (protocol version + identity)
        // merged into every request on the stateless draft path.
        let mut request_meta = Map::new();
        request_meta.insert(
            keys::PROTOCOL_VERSION.into(),
            json!(outcome.version.as_str()),
        );
        request_meta.insert(
            keys::CLIENT_INFO.into(),
            serde_json::to_value(&self.client_info).unwrap_or(Value::Null),
        );
        request_meta.insert(
            keys::CLIENT_CAPABILITIES.into(),
            self.capabilities().to_wire(&outcome.version),
        );
        if let Some(level) = self.log_level
            && outcome.version.is_stateless()
        {
            request_meta.insert(keys::LOG_LEVEL.into(), json!(level));
        }

        let request_meta_value = Value::Object(request_meta.clone());
        let client = Client {
            conn,
            wire_facts: Extensions::new().with(WireVersion(outcome.version.clone())),
            version: outcome.version,
            server_info: outcome.server_info,
            capabilities: neutral::ServerCapabilities::from_wire(&outcome.server_capabilities),
            server_capabilities: outcome.server_capabilities,
            instructions: outcome.instructions,
            request_meta,
            request_meta_value,
            handler: self.handler.clone(),
            tools: Arc::new(CatalogState::default()),
            relisting: Arc::new(tokio::sync::Mutex::new(())),
            abandoned: Arc::new(tokio::sync::Semaphore::new(MAX_ABANDONED_CANCELS)),
            cache,
            lenient_lists: self.lenient_lists,
            lenient_tool_results: self.lenient_tool_results,
        };
        // Log messages are a nicety: a server that refuses the level is
        // still a server to talk to, just without them.
        if let Some(level) = self.log_level
            && !client.version.is_stateless()
            && client.server_supports("logging")
        {
            match client.set_level(level).await {
                Ok(()) => {}
                Err(error @ (ClientError::Closed | ClientError::Transport(_))) => {
                    return Err(error);
                }
                Err(error) => {
                    tracing::warn!(%error, "the server refused logging/setLevel; continuing without log messages");
                }
            }
        }
        Ok(client)
    }

    /// The modern, stateless handshake: a single `server/discover`.
    ///
    /// # Errors
    /// [`ClientError::VersionNegotiation`] when the server answers but its
    /// `supportedVersions` doesn't include the version this client speaks
    /// statelessly. `server/discover` is version-agnostic — a server that
    /// serves only stateful revisions still answers it — so a successful
    /// response is not on its own evidence that the draft path will work.
    /// [`ConnectMode::Auto`] treats this as "fall back to `initialize`".
    pub(super) async fn modern_handshake(&self, conn: &Connection) -> ClientResult<Handshake> {
        let version = ProtocolVersion::LATEST;
        let result = self.discover(conn).await?;

        // The server must advertise a non-empty string array of supported
        // versions; proceeding when `supportedVersions` is absent, malformed,
        // or omits the stateless revision would accept a broken handshake.
        let supported = parse_supported_versions(&result)?;
        if !supported.contains(&version) {
            return Err(ClientError::VersionNegotiation {
                method: request::DISCOVER.to_owned(),
                requested: version,
                supported,
            });
        }

        Ok(Handshake::from_result(version, &result))
    }

    /// [`ConnectMode::Auto`]'s era probe: `Some` for a modern server, `None`
    /// for a legacy one, `Err` when the answer rules out both.
    ///
    /// 2026-07-28 §Backward Compatibility (stdio): "The server returns a
    /// recognized modern JSON-RPC error such as `UnsupportedProtocolVersionError`:
    /// … Do **not** fall back to `initialize`. The server returns any other
    /// error, or does not respond within a reasonable timeout: the server is
    /// legacy … The fallback **MUST NOT** be keyed to one specific error code."
    /// And over HTTP a `400` whose body is not a recognized modern error means
    /// the same. Falling back only on `-32601` stranded python-sdk and FastMCP
    /// servers (`-32602`), go-sdk HTTP servers (a plain-text 400), and any
    /// server that ignores unknown methods (the full request timeout).
    pub(super) async fn probe(&self, conn: &Connection) -> ClientResult<Option<Handshake>> {
        // Silence means legacy only on a byte pipe, where a legacy server may
        // ignore a method it doesn't know. Over HTTP every server answers a
        // POST, legacy ones with a status; a slow one (a cold start) is just
        // slow, and taking it for legacy sent `initialize` to a server that
        // refuses it. There the probe gets the full request timeout, and
        // running out of it is a failure, not a verdict.
        if conn.carries_headers() {
            return match self.discover(conn).await {
                Ok(result) => self.probe_answered(&result),
                Err(ClientError::Timeout) => Err(ClientError::Timeout),
                Err(error) => probe_error(error),
            };
        }
        let wait = self.request_timeout.min(PROBE_TIMEOUT);
        let result = match tokio::time::timeout(wait, self.discover(conn)).await {
            // "does not respond within a reasonable timeout: the server is legacy"
            Err(_elapsed) => return Ok(None),
            Ok(Ok(result)) => result,
            Ok(Err(error)) => return probe_error(error),
        };
        self.probe_answered(&result)
    }

    /// What a `server/discover` answer says about the server's era.
    pub(super) fn probe_answered(&self, result: &Value) -> ClientResult<Option<Handshake>> {
        let listed = parse_supported_versions(result)?;
        if listed.contains(&ProtocolVersion::LATEST) {
            return Ok(Some(Handshake::from_result(
                ProtocolVersion::LATEST,
                result,
            )));
        }
        // Answered, but serving only revisions reached through `initialize`
        // (one this client speaks, which `is_stateful` alone doesn't say).
        if listed
            .iter()
            .any(|v| ProtocolVersion::CLIENT_STATEFUL.contains(v))
        {
            return Ok(None);
        }
        Err(ClientError::VersionNegotiation {
            method: request::DISCOVER.to_owned(),
            requested: ProtocolVersion::LATEST,
            supported: listed,
        })
    }

    /// One `server/discover`, retried once if the server says the version is
    /// unsupported while listing it (a server that changed its mind between
    /// probe and retry).
    pub(super) async fn discover(&self, conn: &Connection) -> ClientResult<Value> {
        let version = ProtocolVersion::LATEST;
        let mut meta = Map::new();
        meta.insert(keys::PROTOCOL_VERSION.into(), json!(version.as_str()));
        meta.insert(
            keys::CLIENT_INFO.into(),
            serde_json::to_value(&self.client_info).unwrap_or(Value::Null),
        );
        meta.insert(
            keys::CLIENT_CAPABILITIES.into(),
            self.capabilities().to_wire(&version),
        );
        let params = json!({ "_meta": Value::Object(meta) });

        let result = match conn.request(request::DISCOVER, Some(params.clone())).await {
            Err(error)
                if error.rpc_code() == Some(codes::UNSUPPORTED_PROTOCOL_VERSION)
                    && error
                        .as_rpc()
                        .and_then(|rpc| rpc.data.as_ref())
                        .and_then(|data| data.get("supported"))
                        .and_then(Value::as_array)
                        .is_some_and(|versions| {
                            versions
                                .iter()
                                .any(|v| v.as_str() == Some(version.as_str()))
                        }) =>
            {
                conn.request(request::DISCOVER, Some(params)).await?
            }
            other => other?,
        };
        Ok(result)
    }

    /// The legacy, stateful handshake: `initialize` then `notifications/initialized`.
    ///
    /// # Errors
    /// [`ClientError::VersionNegotiation`] when the server answers a version
    /// this build cannot speak — the lifecycle spec's instruction in that case
    /// is to disconnect, not to keep talking.
    pub(super) async fn legacy_handshake(&self, conn: &Connection) -> ClientResult<Handshake> {
        let requested = ProtocolVersion::V2025_11_25;
        let params = json!({
            "protocolVersion": requested.as_str(),
            "capabilities": self.capabilities().to_wire(&requested),
            "clientInfo": serde_json::to_value(&self.client_info).unwrap_or(Value::Null),
        });
        let result = conn.request(request::INITIALIZE, Some(params)).await?;

        // The *server* picks: it echoes what we asked for when it serves it,
        // otherwise it names another version it does serve (an older server
        // answers `2025-06-18`). `protocolVersion` is required by every
        // revision's `InitializeResult` schema; silently defaulting a missing,
        // non-string, or empty value would talk to a broken server.
        let negotiated_wire = match result.get("protocolVersion") {
            Some(Value::String(v)) if !v.is_empty() => v.as_str(),
            None => {
                return Err(ClientError::Decode(
                    "initialize result is missing required `protocolVersion`".into(),
                ));
            }
            Some(Value::String(_)) => {
                return Err(ClientError::Decode(
                    "initialize result `protocolVersion` must not be empty".into(),
                ));
            }
            Some(_) => {
                return Err(ClientError::Decode(
                    "initialize result `protocolVersion` must be a string".into(),
                ));
            }
        };
        let negotiated = ProtocolVersion::from_wire(negotiated_wire);
        if !ProtocolVersion::CLIENT_STATEFUL.contains(&negotiated) {
            return Err(ClientError::VersionNegotiation {
                method: request::INITIALIZE.to_owned(),
                requested,
                supported: vec![negotiated],
            });
        }

        // Per the lifecycle spec, the client confirms readiness before issuing
        // further requests.
        //
        // It carries the negotiated-version signal, which is the first frame
        // able to: `initialize` itself has nothing to declare yet. The HTTP
        // transport turns it into the `MCP-Protocol-Version` header the
        // transports spec requires from the first post-`initialize` message
        // onward — this notification is that message — and strips it from the
        // body; other transports sanitize it at the server boundary. Learning
        // the version here is also what lets the transport open its
        // server→client stream now rather than waiting for a request the
        // client may never make.
        // The actor shapes its replies to server requests by revision, and a
        // compliant server may send one the moment `initialized` arrives — so
        // it learns the revision first.
        conn.set_negotiated_version(negotiated.clone());
        conn.notify_with(
            notification::INITIALIZED,
            None,
            Extensions::new().with(WireVersion(negotiated.clone())),
        )
        .await?;
        Ok(Handshake::from_result(negotiated, &result))
    }
}

/// Validate `supportedVersions` from a `server/discover` result: required,
/// non-empty array of non-empty strings.
fn parse_supported_versions(result: &Value) -> ClientResult<Vec<ProtocolVersion>> {
    let arr = match result.get("supportedVersions") {
        Some(Value::Array(arr)) => arr,
        None => {
            return Err(ClientError::Decode(
                "server/discover result is missing required `supportedVersions`".into(),
            ));
        }
        Some(_) => {
            return Err(ClientError::Decode(
                "server/discover result `supportedVersions` must be an array of strings".into(),
            ));
        }
    };
    if arr.is_empty() {
        return Err(ClientError::Decode(
            "server/discover result `supportedVersions` must not be empty".into(),
        ));
    }
    let mut versions = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        match item.as_str() {
            Some(s) if !s.is_empty() => versions.push(ProtocolVersion::from_wire(s)),
            _ => {
                return Err(ClientError::Decode(format!(
                    "supportedVersions[{idx}]: must be a non-empty string"
                )));
            }
        }
    }
    Ok(versions)
}

/// What a failed `server/discover` probe says about the server.
pub(super) fn probe_error(error: ClientError) -> ClientResult<Option<Handshake>> {
    // A recognized modern error: the server is modern, and falling back to
    // `initialize` is what the spec says not to do — unless the versions it
    // does serve are ones reached through `initialize`.
    if let Some(rpc) = error.as_rpc() {
        if rpc.code == codes::UNSUPPORTED_PROTOCOL_VERSION {
            let supported: Vec<ProtocolVersion> = rpc
                .data
                .as_ref()
                .and_then(|d| d.get("supported"))
                .and_then(Value::as_array)
                .map(|v| {
                    v.iter()
                        .filter_map(Value::as_str)
                        .map(ProtocolVersion::from_wire)
                        .collect()
                })
                .unwrap_or_default();
            if supported
                .iter()
                .any(|v| ProtocolVersion::CLIENT_STATEFUL.contains(v))
            {
                return Ok(None);
            }
            return Err(ClientError::VersionNegotiation {
                method: request::DISCOVER.to_owned(),
                requested: ProtocolVersion::LATEST,
                supported,
            });
        }
        if matches!(
            rpc.code,
            codes::MISSING_REQUIRED_CLIENT_CAPABILITY | codes::HEADER_MISMATCH
        ) {
            return Err(error);
        }
        // Any other JSON-RPC error — `-32601`, `-32602`, `-32600`, an
        // implementation-defined code — is a legacy server that did not know
        // the method.
        return Ok(None);
    }
    match &error {
        // A 4xx with no recognized modern error in the body (go-sdk answers
        // with plain text): legacy. Authentication and rate limiting say
        // nothing about the era, so they stay errors.
        ClientError::Http(failure)
            if (400..500).contains(&failure.status)
                && !matches!(failure.status, 401 | 403 | 407 | 429) =>
        {
            Ok(None)
        }
        // The connection's own timeout is the probe timeout's slower cousin.
        ClientError::Timeout => Ok(None),
        _ => Err(error),
    }
}

/// The negotiated facts extracted from a handshake result.
pub(super) struct Handshake {
    pub(super) version: ProtocolVersion,
    pub(super) server_info: Option<Implementation>,
    pub(super) server_capabilities: Value,
    pub(super) instructions: Option<String>,
}

impl Handshake {
    /// Pull `serverInfo` / `capabilities` / `instructions` out of an
    /// `initialize` or `server/discover` result; missing fields degrade
    /// gracefully rather than fail the handshake.
    ///
    /// The two wires disagree on where the server identity lives, so both
    /// places are read. `initialize` (`2025-06-18`/`2025-11-25`) carries a
    /// top-level `serverInfo`; the frozen `2026-07-28` moved it into the
    /// result's `_meta` under `io.modelcontextprotocol/serverInfo`, having
    /// briefly promoted it back to a field during the RC. Preferring `_meta`
    /// costs nothing on the legacy wire, which never sets it.
    pub(super) fn from_result(version: ProtocolVersion, result: &Value) -> Self {
        Self {
            version,
            server_info: result
                .get("_meta")
                .and_then(|m| m.get(keys::SERVER_INFO))
                .or_else(|| result.get("serverInfo"))
                .and_then(|v| serde_json::from_value(v.clone()).ok()),
            server_capabilities: result
                .get("capabilities")
                .cloned()
                .unwrap_or(Value::Object(Map::new())),
            instructions: result
                .get("instructions")
                .and_then(Value::as_str)
                .map(String::from),
        }
    }
}
