//! The TurboMCP client under test, driven by the official conformance harness.
//!
//! This is the mirror image of the server suite. There the harness connects to
//! us as a client; here it *is* the server: for each scenario it stands up a
//! mock MCP server with deliberately awkward behaviour, spawns this binary
//! against it, and referees what we did on the wire.
//!
//! The contract the harness expects (matching every other SDK's client runner):
//!
//! - `argv[1]` — the mock server's URL. Defaults to the harness's usual port so
//!   the binary is still runnable by hand.
//! - `MCP_CONFORMANCE_SCENARIO` — which scenario to run. Unset means
//!   `initialize`, the harness's own default.
//! - `MCP_CONFORMANCE_CONTEXT` — scenario-supplied JSON (e.g. which tools to
//!   call). Absent or unparseable is not an error; it means "no extras".
//! - `MCP_CONFORMANCE_PROTOCOL_VERSION` — the revision this run is scored
//!   against, which decides whether we take the legacy or the stateless path.
//!
//! An unknown scenario exits non-zero rather than silently passing: the harness
//! scores what appeared on the wire, so a scenario we never implemented would
//! otherwise look like a clean run that simply asserted nothing.

use std::process::ExitCode;

use serde::Deserialize;
use serde_json::{Map, Value};
use turbomcp::client::{
    Client, ClientBuilder, ConnectMode, ElicitationHandler, RootsHandler, SamplingHandler,
    connect_http,
};
use turbomcp::neutral;

/// Where the harness serves from when it doesn't say otherwise.
const DEFAULT_URL: &str = "http://127.0.0.1:3000/mcp";

// ─── Scenario context ────────────────────────────────────────────────────────

/// A tool call the scenario wants us to make.
#[derive(Debug, Default, Deserialize)]
struct ContextToolCall {
    name: String,
    #[serde(default)]
    arguments: Option<Map<String, Value>>,
}

/// The scenario-supplied `MCP_CONFORMANCE_CONTEXT` payload.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
struct ScenarioContext {
    #[serde(default, alias = "toolCalls")]
    tool_calls: Vec<ContextToolCall>,
    /// Pre-issued client id, for scenarios that skip dynamic registration.
    /// An `https://` value is a Client ID Metadata Document URL, not a plain
    /// id — that is how the CIMD scenarios hand one over.
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
    /// PKCS#8 PEM private key for RFC 7523 `private_key_jwt` authentication.
    #[serde(default)]
    private_key_pem: Option<String>,
    /// JWS algorithm name (`ES256`, `RS256`, …) for `private_key_jwt`.
    #[serde(default)]
    signing_algorithm: Option<String>,
    /// Enterprise-managed authorization (SEP-990) IdP client id.
    #[serde(default)]
    idp_client_id: Option<String>,
    /// Enterprise-managed authorization (SEP-990) IdP client secret.
    #[serde(default)]
    idp_client_secret: Option<String>,
    /// Enterprise-managed authorization (SEP-990) OIDC ID token from the IdP.
    #[serde(default)]
    idp_id_token: Option<String>,
    /// Enterprise-managed authorization (SEP-990) refresh token from the IdP.
    #[serde(default)]
    idp_refresh_token: Option<String>,
    /// Enterprise-managed authorization (SEP-990) IdP issuer URL.
    #[serde(default)]
    idp_issuer: Option<String>,
    /// Enterprise-managed authorization (SEP-990) IdP token endpoint URL.
    #[serde(default)]
    idp_token_endpoint: Option<String>,
    /// Workload identity federation (SEP-1933) valid workload JWT assertion.
    #[serde(default)]
    valid_jwt: Option<String>,
    /// Workload identity federation (SEP-1933) wrong-audience JWT assertion.
    #[serde(default)]
    #[allow(dead_code, reason = "parsed from WIF conformance context")]
    wrong_audience_jwt: Option<String>,
    /// Workload identity federation (SEP-1933) expired JWT assertion.
    #[serde(default)]
    #[allow(dead_code, reason = "parsed from WIF conformance context")]
    expired_jwt: Option<String>,
}

impl ScenarioContext {
    fn from_env() -> Self {
        let Ok(raw) = std::env::var("MCP_CONFORMANCE_CONTEXT") else {
            return Self::default();
        };
        // Logged rather than swallowed: "the scenario asked for specific tool
        // calls and we silently made up our own" is otherwise invisible, and
        // it looks exactly like a scenario that supplied no context at all.
        match serde_json::from_str(&raw) {
            Ok(context) => context,
            Err(err) => {
                eprintln!("context parse failed ({err})");
                Self::default()
            }
        }
    }
}

// ─── Client handlers ─────────────────────────────────────────────────────────

/// Declines everything. `elicit` has no safe default, so even the do-nothing
/// handler has to answer it — declining is always a valid response.
#[derive(Clone, Copy)]
struct Basic;

#[turbomcp::client::async_trait]
impl ElicitationHandler for Basic {
    async fn elicit(
        &self,
        _ctx: &turbomcp::client::HandlerContext,
        _request: neutral::ElicitParams,
    ) -> turbomcp::client::ClientResult<neutral::ElicitOutcome> {
        Ok(neutral::ElicitOutcome::new(
            neutral::ElicitAction::Decline,
            Map::new(),
        ))
    }
}

#[turbomcp::client::async_trait]
impl SamplingHandler for Basic {
    async fn create_message(
        &self,
        _ctx: &turbomcp::client::HandlerContext,
        _params: neutral::CreateMessageParams,
    ) -> turbomcp::client::ClientResult<neutral::CreateMessageResult> {
        Ok(sample_message())
    }
}

#[turbomcp::client::async_trait]
impl RootsHandler for Basic {
    async fn list_roots(
        &self,
        _ctx: &turbomcp::client::HandlerContext,
    ) -> turbomcp::client::ClientResult<neutral::ListRootsResult> {
        Ok(neutral::ListRootsResult::default())
    }
}

/// Accepts every elicitation, filling the requested form from its own schema.
///
/// SEP-1034 marks form fields with a `default`, and the scenario checks that a
/// client offering `elicitation` honours them exactly rather than declining or
/// inventing values — so [`sample_value`] consults `default` before anything
/// else. Fields without one still get a type-appropriate value: the MRTR
/// scenarios elicit a plain `confirmed: boolean` with no default, and a client
/// that answered nothing would stall the loop they exist to score.
#[derive(Clone, Copy)]
struct AutoAnswer;

#[turbomcp::client::async_trait]
impl ElicitationHandler for AutoAnswer {
    async fn elicit(
        &self,
        _ctx: &turbomcp::client::HandlerContext,
        request: neutral::ElicitParams,
    ) -> turbomcp::client::ClientResult<neutral::ElicitOutcome> {
        let mut content = Map::new();
        if let Some(properties) = request
            .requested_schema
            .get("properties")
            .and_then(Value::as_object)
        {
            for (name, property) in properties {
                content.insert(name.clone(), sample_value(property));
            }
        }
        Ok(neutral::ElicitOutcome::new(
            neutral::ElicitAction::Accept,
            content,
        ))
    }
}

#[turbomcp::client::async_trait]
impl SamplingHandler for AutoAnswer {
    async fn create_message(
        &self,
        _ctx: &turbomcp::client::HandlerContext,
        _params: neutral::CreateMessageParams,
    ) -> turbomcp::client::ClientResult<neutral::CreateMessageResult> {
        Ok(sample_message())
    }
}

#[turbomcp::client::async_trait]
impl RootsHandler for AutoAnswer {
    async fn list_roots(
        &self,
        _ctx: &turbomcp::client::HandlerContext,
    ) -> turbomcp::client::ClientResult<neutral::ListRootsResult> {
        Ok(neutral::ListRootsResult::default())
    }
}

/// A fixed, obviously synthetic completion for `sampling/createMessage`.
///
/// The scenarios score that we answered and the shape we answered in, not the
/// text, so there is nothing to gain from pretending to have a model here.
fn sample_message() -> neutral::CreateMessageResult {
    neutral::CreateMessageResult::text(
        "turbomcp-conformance-stub",
        "conformance-client sampling stub",
    )
}

// ─── Connecting ──────────────────────────────────────────────────────────────

/// Which handshake this run should take.
///
/// The harness tells us the revision it is scoring; `2026-07-28` is the
/// stateless `server/discover` path and the dated revisions before it are the
/// `initialize` handshake. We pin the mode rather than letting [`ConnectMode`]
/// probe, because a scenario scoring the legacy handshake must not be answered
/// by a `server/discover` that happens to succeed.
fn connect_mode() -> ConnectMode {
    match std::env::var("MCP_CONFORMANCE_PROTOCOL_VERSION").as_deref() {
        Ok("2026-07-28") => ConnectMode::Stateless,
        Ok(_) => ConnectMode::Stateful,
        // The harness only omits this for scenarios that predate the split.
        Err(_) => ConnectMode::Auto,
    }
}

/// Connect, registering all three server→client handlers.
///
/// Elicitation, roots and sampling are all registered because SEP-2575 scores
/// whether a client *declares* what it can service, and a capability we stay
/// quiet about is a check the harness skips rather than grades. Registering is
/// what declares now, so the two cannot disagree: each of the three is backed
/// by a real answer on the type being passed in.
async fn connect<H>(url: &str, handler: H) -> Result<Client, String>
where
    H: ElicitationHandler + SamplingHandler + RootsHandler + Clone,
{
    let builder = ClientBuilder::new("turbomcp-conformance-client", env!("CARGO_PKG_VERSION"))
        .with_elicitation(handler.clone())
        .with_sampling(handler.clone())
        .with_roots(handler)
        .with_connect_mode(connect_mode());
    connect_http(builder, url)
        .await
        .map_err(|err| format!("connect to {url}: {err}"))
}

// ─── Scenario bodies ─────────────────────────────────────────────────────────

/// Connect, enumerate tools, disconnect.
///
/// Enough for every scenario that scores the handshake itself, or that checks
/// we *didn't* do something while listing (`json-schema-ref-no-deref` passes
/// when we never fetch the network `$ref` in a tool's schema).
async fn run_handshake_only(url: &str) -> Result<(), String> {
    // Capabilities are declared even here, where nothing will exercise them:
    // `request-metadata` scores the *declaration* itself (SEP-2575), and with
    // `None` those three checks were skipped rather than graded.
    let client = connect(url, Basic).await?;
    report_tools(&client).await;
    close(client).await;
    Ok(())
}

/// Connect and call the tools the scenario named — or, when it named none,
/// every tool the server advertises.
///
/// Arguments come from the scenario when it supplies them and are otherwise
/// synthesized from each tool's `inputSchema`: the harness sets
/// `MCP_CONFORMANCE_CONTEXT` only for scenarios that ask for something
/// specific, so a scenario refereeing a plain `tools/call` (`add_numbers`
/// wants two *numbers*) is unreachable with empty arguments.
async fn run_tool_calls(
    url: &str,
    context: &ScenarioContext,
    all_methods: bool,
) -> Result<(), String> {
    // Elicitation is advertised unconditionally: a tool call is exactly where a
    // server asks the client something back, and the MRTR scenarios only reach
    // their checks if we are eligible to be asked.
    let client = connect(url, AutoAnswer).await?;

    // Always list first, even when the scenario dictates the calls: listing is
    // what teaches the client which arguments a tool marks `x-mcp-header`, and
    // without it `tools/call` mirrors nothing and the SEP-2243 header checks
    // have no headers to referee.
    let tools = list_tools(&client).await;

    if context.tool_calls.is_empty() {
        for tool in &tools {
            let arguments =
                synthesize_arguments(&tool.input_schema, populates_optional_headers(&tool.name));
            call(&client, &tool.name, arguments).await;
        }
    } else {
        for spec in &context.tool_calls {
            call(
                &client,
                &spec.name,
                spec.arguments.clone().unwrap_or_default(),
            )
            .await;
        }
    }

    if all_methods {
        exercise_prompts_and_resources(&client).await;
    }

    close(client).await;
    Ok(())
}

/// Drive `prompts/list`, `prompts/get`, `resources/list` and `resources/read`
/// once each.
///
/// SEP-2243 requires `Mcp-Method` on every request and `Mcp-Name` on the ones
/// that name a thing, and the harness checks that per method. It can only check
/// the methods it saw, so while this binary only ever called tools, eight of
/// those checks reported `SKIPPED` and were counted as "info" — the header
/// mirror was verified for `tools/*` and assumed for everything else.
///
/// Failures are logged, not fatal: a scenario's mock server is free to serve no
/// prompts or no resources, and that is not this binary misbehaving.
async fn exercise_prompts_and_resources(client: &Client) {
    match client.list_all_prompts().await {
        Ok(prompts) => {
            eprintln!("prompts: {}", prompts.len());
            if let Some(prompt) = prompts.first() {
                let arguments: std::collections::BTreeMap<String, String> = prompt
                    .arguments
                    .iter()
                    .map(|a| (a.name.clone(), "conformance".to_owned()))
                    .collect();
                match client.get_prompt(&prompt.name).arguments(arguments).await {
                    Ok(_) => eprintln!("got prompt {}", prompt.name),
                    Err(err) => eprintln!("get_prompt {} failed: {err}", prompt.name),
                }
            }
        }
        Err(err) => eprintln!("list_prompts failed: {err}"),
    }

    match client.list_all_resources().await {
        Ok(resources) => {
            eprintln!("resources: {}", resources.len());
            if let Some(resource) = resources.first() {
                match client.read_resource(&resource.uri).await {
                    Ok(_) => eprintln!("read resource {}", resource.uri),
                    Err(err) => eprintln!("read_resource {} failed: {err}", resource.uri),
                }
            }
        }
        Err(err) => eprintln!("list_resources failed: {err}"),
    }
}

/// List tools, then hand one tool's `inputSchema` straight back to the server
/// through the scenario's echo tool.
///
/// SEP-2106: a client must carry a tool's schema verbatim — `$defs`,
/// `$anchor`, `$ref`, `if`/`then`/`else` and every other 2020-12 keyword it
/// does not itself understand. The referee compares what it served against
/// what we echoed, so anything we normalize away shows up as a diff.
async fn run_schema_echo(url: &str) -> Result<(), String> {
    const SUBJECT: &str = "json_schema_2020_12_tool";
    const ECHO: &str = "json_schema_echo";

    let client = connect(url, Basic).await?;
    let tools = list_tools(&client).await;

    match tools.iter().find(|t| t.name == SUBJECT) {
        Some(subject) => {
            let mut arguments = Map::new();
            arguments.insert("schema".to_string(), subject.input_schema.clone());
            call(&client, ECHO, arguments).await;
        }
        None => eprintln!("{SUBJECT} not advertised; nothing to echo"),
    }

    close(client).await;
    Ok(())
}

/// Call the tool whose stream the scenario severs, so the client's SSE retry is
/// what gets scored.
async fn run_sse_retry(url: &str) -> Result<(), String> {
    let client = connect(url, Basic).await?;
    for tool in report_tools(&client).await {
        if tool.contains("reconnect") {
            call(&client, &tool, Map::new()).await;
        }
    }
    close(client).await;
    Ok(())
}

// ─── Auth ────────────────────────────────────────────────────────────────────

/// Where the mock authorization server sends the browser back. Never listened
/// on: [`run_auth`] reads the redirect out of the `Location` header instead of
/// completing it, which is what makes the flow runnable headlessly.
const REDIRECT_URI: &str = "http://localhost:8090/callback";

/// Drive the full OAuth 2.1 flow against the scenario's mock authorization
/// server, then use the token on a real MCP session.
///
/// Errors propagate. Roughly half the `auth/*` scenarios are negative — a
/// mismatched `iss`, an issuer that doesn't match its metadata, a resource the
/// token was not issued for — and for those the *correct* client behaviour is
/// to refuse. The harness marks them `allowClientError`, so exiting non-zero is
/// how we report "we declined", while on a positive scenario the same exit is
/// the failure it looks like.
async fn run_auth(url: &str, context: &ScenarioContext) -> Result<(), String> {
    use turbomcp::auth::client::{
        ClientCredentials, DynamicRegistration, OAuthClient, RegistrationStrategy,
    };

    let strategy = match context.client_id.as_deref() {
        // A `client_id` that is an HTTPS URL is a metadata document, used
        // verbatim as the id rather than registered for.
        Some(id) if id.starts_with("https://") => {
            RegistrationStrategy::metadata_document(id.to_string())
        }
        Some(id) => {
            let credentials = match context.client_secret.as_deref() {
                Some(secret) => ClientCredentials::confidential(id, secret),
                None => ClientCredentials::public(id),
            };
            // The scenario hands us credentials without naming their issuer:
            // they are for whichever authorization server the resource names,
            // which is the scenario's premise. A real deployment knows the
            // issuer it registered at; here it is discovered, and the binding
            // is made explicitly rather than by default.
            let probe = OAuthClient::new(
                url,
                REDIRECT_URI,
                RegistrationStrategy::Dynamic(DynamicRegistration::native(
                    "turbomcp-conformance-client",
                    vec![REDIRECT_URI.to_string()],
                )),
            )
            .with_network_policy(turbomcp::auth::NetworkPolicy::default())
            .map_err(|e| e.to_string())?;
            let issuer = probe
                .discover(None)
                .await
                .map_err(|e| e.to_string())?
                .server
                .issuer;
            RegistrationStrategy::preregistered(credentials, issuer)
        }
        None if std::env::var("MCP_CONFORMANCE_SCENARIO").as_deref() == Ok("auth/basic-cimd") => {
            RegistrationStrategy::metadata_document(
                "https://conformance-test.local/client-metadata.json",
            )
        }
        None => RegistrationStrategy::Dynamic(DynamicRegistration::native(
            "turbomcp-conformance-client",
            vec![REDIRECT_URI.to_string()],
        )),
    };

    // The conformance suite serves its authorization server on localhost.
    let oauth = OAuthClient::new(url, REDIRECT_URI, strategy)
        .with_network_policy(turbomcp::auth::NetworkPolicy::default())
        .map_err(|e| e.to_string())?;
    let source = std::sync::Arc::new(turbomcp::client::oauth::OAuthSession::new(
        oauth,
        std::sync::Arc::new(MockConsent),
    ));
    run_bearer_session(url, source, None).await
}

/// Discover the resource's primary authorization-server issuer URL from its
/// RFC 9728 Protected Resource Metadata under the localhost-permissive policy.
async fn discover_issuer(url: &str) -> Result<String, String> {
    let http = turbomcp::auth::NetworkPolicy::default()
        .policy_client()
        .map_err(|e| e.to_string())?;
    let prm = turbomcp::auth::client::discovery::discover_protected_resource_with(&http, url, None)
        .await
        .map_err(|e| e.to_string())?;
    prm.authorization_servers
        .into_iter()
        .next()
        .ok_or_else(|| "protected resource metadata named no authorization server".to_owned())
}

/// Connect over HTTP with `source` as the bearer provider, enumerate and call
/// every advertised tool, and cleanly close the session.
async fn run_bearer_session(
    url: &str,
    source: std::sync::Arc<dyn turbomcp::client::BearerSource>,
    extension: Option<(&'static str, Value)>,
) -> Result<(), String> {
    let transport = turbomcp::client::HttpClientTransport::new(url)
        .map_err(|e| e.to_string())?
        .with_bearer_source(source);
    let mut builder = ClientBuilder::new("turbomcp-conformance-client", env!("CARGO_PKG_VERSION"))
        .with_elicitation(AutoAnswer)
        .with_sampling(AutoAnswer)
        .with_roots(AutoAnswer)
        .with_connect_mode(connect_mode());
    if let Some((id, settings)) = extension {
        builder = builder.with_extension(id, settings);
    }
    let client = turbomcp::client::connect_http_transport(builder, transport)
        .await
        .map_err(|e| e.to_string())?;
    let tools = client.list_all_tools().await.map_err(|e| e.to_string())?;
    let mut refusal = None;
    for tool in tools {
        let arguments =
            synthesize_arguments(&tool.input_schema, populates_optional_headers(&tool.name));
        if let Err(err) = client.call_tool(&tool.name).arguments(arguments).await {
            if matches!(&err, turbomcp::client::ClientError::Http(failure) if matches!(failure.status, 401 | 403))
            {
                refusal = Some(err.to_string());
                break;
            }
            eprintln!("call {} failed: {err}", tool.name);
        }
    }
    close(client).await;
    refusal.map_or(Ok(()), Err)
}

/// Client-credentials flow with `client_secret_basic` (SEP-1046).
async fn run_client_credentials_basic(url: &str, context: &ScenarioContext) -> Result<(), String> {
    use turbomcp::auth::client::{
        ClientAuthMethod, ClientCredentials, MachineAuthorization, machine,
    };

    let client_id = context
        .client_id
        .as_deref()
        .unwrap_or("conformance-test-client");
    let client_secret = context
        .client_secret
        .as_deref()
        .unwrap_or("conformance-test-secret");
    let issuer = discover_issuer(url).await?;
    let engine = MachineAuthorization::new(
        url,
        issuer,
        ClientCredentials::confidential(client_id, client_secret),
    )
    .with_network_policy(turbomcp::auth::NetworkPolicy::default())
    .map_err(|e| e.to_string())?
    .with_client_auth_method(ClientAuthMethod::ClientSecretBasic);
    let source = std::sync::Arc::new(turbomcp::client::oauth::MachineSession::client_credentials(
        engine,
    ));
    run_bearer_session(
        url,
        source,
        Some((machine::EXTENSION_ID, serde_json::json!({}))),
    )
    .await
}

/// Client-credentials flow with RFC 7523 `private_key_jwt` (SEP-1046).
async fn run_client_credentials_jwt(url: &str, context: &ScenarioContext) -> Result<(), String> {
    use turbomcp::auth::client::{
        ClientAssertion, ClientCredentials, MachineAuthorization, machine,
    };
    use turbomcp::auth::{Algorithm, SigningKey};

    let client_id = context
        .client_id
        .as_deref()
        .unwrap_or("conformance-test-client");
    let pem = context
        .private_key_pem
        .as_deref()
        .ok_or_else(|| "missing private_key_pem in scenario context".to_owned())?;
    let alg_name = context
        .signing_algorithm
        .as_deref()
        .ok_or_else(|| "missing signing_algorithm in scenario context".to_owned())?;
    let (algorithm, key) = match alg_name {
        "RS256" => (Algorithm::RS256, SigningKey::from_rsa_pem(pem.as_bytes())),
        "RS384" => (Algorithm::RS384, SigningKey::from_rsa_pem(pem.as_bytes())),
        "RS512" => (Algorithm::RS512, SigningKey::from_rsa_pem(pem.as_bytes())),
        "PS256" => (Algorithm::PS256, SigningKey::from_rsa_pem(pem.as_bytes())),
        "PS384" => (Algorithm::PS384, SigningKey::from_rsa_pem(pem.as_bytes())),
        "PS512" => (Algorithm::PS512, SigningKey::from_rsa_pem(pem.as_bytes())),
        "ES256" => (Algorithm::ES256, SigningKey::from_ec_pem(pem.as_bytes())),
        "ES384" => (Algorithm::ES384, SigningKey::from_ec_pem(pem.as_bytes())),
        "EdDSA" => (Algorithm::EdDSA, SigningKey::from_ed_pem(pem.as_bytes())),
        other => return Err(format!("unsupported signing_algorithm: {other}")),
    };
    let key = key.map_err(|e| format!("parse private_key_pem ({alg_name}): {e}"))?;
    let issuer = discover_issuer(url).await?;
    let engine = MachineAuthorization::new(url, issuer, ClientCredentials::public(client_id))
        .with_network_policy(turbomcp::auth::NetworkPolicy::default())
        .map_err(|e| e.to_string())?
        .with_private_key_jwt(ClientAssertion::new(key, algorithm));
    let source = std::sync::Arc::new(turbomcp::client::oauth::MachineSession::client_credentials(
        engine,
    ));
    run_bearer_session(
        url,
        source,
        Some((machine::EXTENSION_ID, serde_json::json!({}))),
    )
    .await
}

/// Which enterprise SSO credential the EMA scenario hands the client.
enum EmaSubject {
    /// `auth/enterprise-managed-authorization`: an OIDC ID token.
    IdToken,
    /// `auth/enterprise-managed-authorization-refresh-token`: an IdP refresh token.
    RefreshToken,
}

struct StaticAssertion(turbomcp::auth::client::IdentityAssertion);

#[turbomcp::client::async_trait]
impl turbomcp::client::oauth::AssertionSource for StaticAssertion {
    async fn identity_assertion(&self) -> Option<turbomcp::auth::client::IdentityAssertion> {
        Some(self.0.clone())
    }
}

/// Enterprise-Managed Authorization (SEP-990): IdP token exchange for an ID-JAG
/// followed by RFC 7523 JWT bearer redemption at the resource authorization server.
async fn run_enterprise_managed_auth(
    url: &str,
    context: &ScenarioContext,
    subject: EmaSubject,
) -> Result<(), String> {
    use turbomcp::auth::client::{
        AssertionKind, ClientCredentials, EnterpriseAuthorization, IdentityAssertion,
        IdentityProvider, enterprise,
    };

    let client_id = context
        .client_id
        .as_deref()
        .ok_or_else(|| "missing client_id in scenario context".to_owned())?;
    let res_creds = match context.client_secret.as_deref() {
        Some(secret) => ClientCredentials::confidential(client_id, secret),
        None => ClientCredentials::public(client_id),
    };
    let idp_client_id = context
        .idp_client_id
        .as_deref()
        .ok_or_else(|| "missing idp_client_id in scenario context".to_owned())?;
    let idp_token_endpoint = context
        .idp_token_endpoint
        .as_deref()
        .ok_or_else(|| "missing idp_token_endpoint in scenario context".to_owned())?;

    let (idp_creds, assertion) = match subject {
        EmaSubject::IdToken => {
            let id_token = context
                .idp_id_token
                .as_deref()
                .ok_or_else(|| "missing idp_id_token in scenario context".to_owned())?;
            let creds = match context.idp_client_secret.as_deref() {
                Some(secret) => ClientCredentials::confidential(idp_client_id, secret),
                None => ClientCredentials::public(idp_client_id),
            };
            (creds, IdentityAssertion::id_token(id_token))
        }
        EmaSubject::RefreshToken => {
            let refresh_token = context
                .idp_refresh_token
                .as_deref()
                .ok_or_else(|| "missing idp_refresh_token in scenario context".to_owned())?;
            let secret = context
                .idp_client_secret
                .as_deref()
                .ok_or_else(|| "missing idp_client_secret in scenario context".to_owned())?;
            (
                ClientCredentials::confidential(idp_client_id, secret),
                IdentityAssertion::new(refresh_token, AssertionKind::RefreshToken),
            )
        }
    };

    let idp = match context.idp_issuer.as_deref() {
        Some(idp_issuer) => {
            IdentityProvider::with_issuer(idp_issuer, idp_token_endpoint, idp_creds)
        }
        None => IdentityProvider::new(idp_token_endpoint, idp_creds),
    };
    let issuer = discover_issuer(url).await?;
    // The conformance mock AS omits `authorization_grant_profiles_supported` in
    // its RFC 8414 metadata; allow discovery without that optional hint here.
    let engine = EnterpriseAuthorization::new(url, issuer, idp, res_creds)
        .with_network_policy(turbomcp::auth::NetworkPolicy::default())
        .map_err(|e| e.to_string())?
        .with_require_grant_profile(false);
    let source = std::sync::Arc::new(turbomcp::client::oauth::EnterpriseSession::new(
        engine,
        std::sync::Arc::new(StaticAssertion(assertion)),
    ));
    run_bearer_session(
        url,
        source,
        Some((enterprise::EXTENSION_ID, serde_json::json!({}))),
    )
    .await
}

/// Cross-app access flow (SEP-1046): delegates to enterprise token exchange when
/// IdP context is supplied, otherwise falls back to standard OAuth 2.1.
async fn run_cross_app_access(url: &str, context: &ScenarioContext) -> Result<(), String> {
    if context.idp_token_endpoint.is_some() {
        if context.idp_id_token.is_some() {
            return run_enterprise_managed_auth(url, context, EmaSubject::IdToken).await;
        }
        if context.idp_refresh_token.is_some() {
            return run_enterprise_managed_auth(url, context, EmaSubject::RefreshToken).await;
        }
    }
    run_auth(url, context).await
}

struct StaticWorkloadAssertion(String);

impl turbomcp::auth::client::WorkloadAssertionSource for StaticWorkloadAssertion {
    fn workload_assertion<'a>(
        &'a self,
        _audience: &'a str,
        _resource: &'a str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        turbomcp::client::Zeroizing<String>,
                        turbomcp::auth::client::OAuthClientError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        let token = turbomcp::client::Zeroizing::new(self.0.clone());
        Box::pin(std::future::ready(Ok(token)))
    }
}

/// Workload Identity Federation (`jwt-bearer`, SEP-1933 / RFC 7523 §2.1).
async fn run_wif_jwt_bearer(url: &str, context: &ScenarioContext) -> Result<(), String> {
    use turbomcp::auth::client::{ClientCredentials, WorkloadIdentityAuthorization};

    let assertion = context
        .valid_jwt
        .as_deref()
        .ok_or_else(|| "missing valid_jwt in scenario context".to_owned())?;
    let issuer = discover_issuer(url).await?;
    let mut engine = WorkloadIdentityAuthorization::new(url, issuer)
        .with_network_policy(turbomcp::auth::NetworkPolicy::default())
        .map_err(|e| e.to_string())?;
    if let Some(client_id) = context.client_id.as_deref() {
        engine = engine.with_credentials(ClientCredentials::public(client_id));
    }
    let source = std::sync::Arc::new(turbomcp::client::oauth::WorkloadSession::new(
        engine,
        std::sync::Arc::new(StaticWorkloadAssertion(assertion.to_owned())),
    ));
    run_bearer_session(url, source, None).await
}

struct MockConsent;

#[turbomcp::client::async_trait]
impl turbomcp::client::oauth::AuthorizationHandler for MockConsent {
    async fn authorize(&self, url: &str) -> Result<turbomcp::auth::client::CallbackParams, String> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;
        authorize(&http, url).await
    }
}

/// Follow the authorization request one hop and read the response out of the
/// `Location` header.
///
/// A real client opens a browser here and receives the redirect on a loopback
/// listener. The mock server auto-approves, so the redirect comes straight back
/// on the response and there is nothing to listen for.
async fn authorize(
    http: &reqwest::Client,
    authorize_url: &str,
) -> Result<turbomcp::auth::client::CallbackParams, String> {
    let resp = http
        .get(authorize_url)
        .send()
        .await
        .map_err(|e| format!("authorization request failed: {e}"))?;
    let status = resp.status();
    let location = resp
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            format!("authorization endpoint answered {status} with no Location header")
        })?;
    Ok(turbomcp::auth::client::CallbackParams::from_query(location))
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

/// List every tool, logging what came back.
async fn list_tools(client: &Client) -> Vec<neutral::Tool> {
    match client.list_all_tools().await {
        Ok(tools) => {
            let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
            eprintln!("tools: {}", names.join(", "));
            tools
        }
        Err(err) => {
            eprintln!("list_tools failed: {err}");
            Vec::new()
        }
    }
}

/// List tools only for their names (scenarios that score the listing itself).
async fn report_tools(client: &Client) -> Vec<String> {
    list_tools(client)
        .await
        .into_iter()
        .map(|t| t.name)
        .collect()
}

/// Call one tool, logging the outcome either way.
///
/// A failure is not this binary's failure: several scenarios provoke a
/// tool-level error deliberately, and the referee scores what appeared on the
/// wire rather than what we did with the answer.
async fn call(client: &Client, name: &str, arguments: Map<String, Value>) {
    match client.call_tool(name).arguments(arguments).await {
        Ok(_) => eprintln!("called {name}"),
        Err(err) => eprintln!("call {name} failed: {err}"),
    }
}

/// Whether to populate a tool's *optional* `x-mcp-header` parameters.
///
/// The custom-header scenario serves two tools whose schemas are byte-identical
/// — same properties, same annotations, same `required` list — and asks
/// opposite things of them. One must carry every mirrored parameter, so the
/// base64 encoder is exercised on values that aren't token-safe. The other must
/// leave the optional ones absent, so their headers are omitted. Nothing in the
/// schema tells them apart, so no schema-driven rule can satisfy both and the
/// runner has to carry the scenario's intent itself. The name is the only
/// signal the scenario gives, which is why it is read here.
fn populates_optional_headers(tool_name: &str) -> bool {
    !tool_name.ends_with("_null")
}

/// Build an argument object satisfying a tool's `inputSchema`.
///
/// The `required` properties are always filled, because the call is invalid
/// without them. Properties annotated `x-mcp-header` are filled too when
/// `optional_headers` is set: the annotation declares that the value is
/// mirrored into an `Mcp-Param-*` header, so omitting it means the mirroring
/// under test never happens. Everything else is left absent — an optional
/// property is legitimately omittable, and inventing values risks tripping a
/// scenario watching for exactly what we send.
fn synthesize_arguments(schema: &Value, optional_headers: bool) -> Map<String, Value> {
    let mut arguments = Map::new();
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return arguments;
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    for (name, property) in properties {
        let mirrored = optional_headers && property.get("x-mcp-header").is_some();
        if !mirrored && !required.contains(&name.as_str()) {
            continue;
        }
        let value = if mirrored {
            header_sample_value(property)
        } else {
            sample_value(property)
        };
        arguments.insert(name.clone(), value);
    }
    arguments
}

/// A value for a parameter that will be mirrored into an `Mcp-Param-*` header.
///
/// Same as [`sample_value`], except that a string gets one that is *not*
/// token-safe. SEP-2243 requires such a value to be base64-encoded on the wire,
/// and a client that only ever mirrors plain ASCII never exercises the encoder
/// — the suite reports that as a check it declared but never got to observe,
/// which is a hole in the testing rather than a passing client.
fn header_sample_value(property: &Value) -> Value {
    match property.get("type").and_then(Value::as_str) {
        Some("string") if property.get("default").is_none() && property.get("enum").is_none() => {
            Value::String("héllo wörld".to_string())
        }
        _ => sample_value(property),
    }
}

/// A value satisfying one property schema: whatever the schema itself suggests
/// (`default`, then the first `enum` member), else a placeholder for its type.
fn sample_value(property: &Value) -> Value {
    if let Some(default) = property.get("default") {
        return default.clone();
    }
    if let Some(first) = property
        .get("enum")
        .and_then(Value::as_array)
        .and_then(|members| members.first())
    {
        return first.clone();
    }
    match property.get("type").and_then(Value::as_str) {
        Some("number" | "integer") => Value::from(1),
        Some("boolean") => Value::Bool(true),
        Some("array") => Value::Array(Vec::new()),
        Some("object") => Value::Object(Map::new()),
        // Absent or unrecognized `type`: a string is the safest guess, and a
        // schema too exotic to sample is the scenario's business, not ours.
        _ => Value::String("conformance".to_string()),
    }
}

/// End the session cleanly so the HTTP transport sends its session-terminating
/// `DELETE` before the scenario process exits.
async fn close(client: Client) {
    client.close().await;
}

// ─── Main ────────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> ExitCode {
    let url = std::env::args().nth(1).unwrap_or_else(|| {
        eprintln!("no server URL in argv[1]; defaulting to {DEFAULT_URL}");
        DEFAULT_URL.to_string()
    });
    let scenario =
        std::env::var("MCP_CONFORMANCE_SCENARIO").unwrap_or_else(|_| "initialize".to_string());
    let context = ScenarioContext::from_env();

    eprintln!("scenario {scenario} against {url} ({:?})", connect_mode());

    let result = match scenario.as_str() {
        // Handshake, and the scenarios that score a plain listing.
        "initialize" | "json-schema-ref-no-deref" | "request-metadata" => {
            run_handshake_only(&url).await
        }

        "json-schema-2020-12-preservation" => run_schema_echo(&url).await,

        // Scenarios that need a `tools/call` on the wire to referee — including
        // the MRTR ones, whose whole subject is what the client does with an
        // `input_required` result it gets back from one.
        "tools_call" | "elicitation-sep1034-client-defaults" | "sep-2322-client-request-state" => {
            run_tool_calls(&url, &context, false).await
        }

        // The header scenarios referee SEP-2243 per method, so they need more
        // than `tools/*` on the wire or the prompts and resources checks have
        // nothing to look at and report `SKIPPED`.
        "http-standard-headers" | "http-custom-headers" | "http-invalid-tool-headers" => {
            run_tool_calls(&url, &context, true).await
        }

        "sse-retry" => run_sse_retry(&url).await,

        // OAuth extension scenarios (SEP-1046, SEP-990, SEP-1933).
        "auth/client-credentials-basic" => run_client_credentials_basic(&url, &context)
            .await
            .map_err(|err| format!("auth/client-credentials-basic: {err}")),
        "auth/client-credentials-jwt" => run_client_credentials_jwt(&url, &context)
            .await
            .map_err(|err| format!("auth/client-credentials-jwt: {err}")),
        "auth/enterprise-managed-authorization" => {
            run_enterprise_managed_auth(&url, &context, EmaSubject::IdToken)
                .await
                .map_err(|err| format!("auth/enterprise-managed-authorization: {err}"))
        }
        "auth/enterprise-managed-authorization-refresh-token" => {
            run_enterprise_managed_auth(&url, &context, EmaSubject::RefreshToken)
                .await
                .map_err(|err| {
                    format!("auth/enterprise-managed-authorization-refresh-token: {err}")
                })
        }
        "auth/cross-app-access-complete-flow" => run_cross_app_access(&url, &context)
            .await
            .map_err(|err| format!("auth/cross-app-access-complete-flow: {err}")),
        "auth/wif-jwt-bearer" => run_wif_jwt_bearer(&url, &context)
            .await
            .map_err(|err| format!("auth/wif-jwt-bearer: {err}")),

        // Remaining `auth/` scenarios run the standard Authorization Code + PKCE
        // flow; what varies is how the scenario's mock authorization server
        // misbehaves, and the referee scores what we did about it.
        auth if auth.starts_with("auth/") => run_auth(&url, &context)
            .await
            .map_err(|err| format!("{auth}: {err}")),

        unknown => {
            // Not a pass. See the module docs: an unimplemented scenario that
            // exited 0 would be indistinguishable from a clean run.
            Err(format!("unsupported scenario {unknown}"))
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("conformance-client: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scenario_context_accepts_camel_case_tool_calls() {
        let context: ScenarioContext = serde_json::from_value(json!({
            "toolCalls": [{
                "name": "test_custom_headers",
                "arguments": { "region": "us-west1" }
            }]
        }))
        .expect("valid conformance context");

        assert_eq!(context.tool_calls.len(), 1);
        assert_eq!(context.tool_calls[0].name, "test_custom_headers");
        assert_eq!(
            context.tool_calls[0]
                .arguments
                .as_ref()
                .and_then(|a| a.get("region"))
                .and_then(Value::as_str),
            Some("us-west1")
        );
    }

    #[test]
    fn scenario_context_decodes_extension_fields() {
        let context: ScenarioContext = serde_json::from_value(json!({
            "tool_calls": [{ "name": "ping" }],
            "client_id": "cid",
            "client_secret": "csec",
            "private_key_pem": "-----BEGIN PRIVATE KEY-----\n...",
            "signing_algorithm": "ES256",
            "idp_client_id": "idp-cid",
            "idp_client_secret": "idp-csec",
            "idp_id_token": "id-tok",
            "idp_refresh_token": "ref-tok",
            "idp_issuer": "http://127.0.0.1:9000",
            "idp_token_endpoint": "http://127.0.0.1:9000/token",
            "valid_jwt": "eyJ.valid.sig",
            "wrong_audience_jwt": "eyJ.wrong.sig",
            "expired_jwt": "eyJ.expired.sig"
        }))
        .expect("valid extension context");

        assert_eq!(context.tool_calls.len(), 1);
        assert_eq!(context.client_id.as_deref(), Some("cid"));
        assert_eq!(context.client_secret.as_deref(), Some("csec"));
        assert_eq!(
            context.private_key_pem.as_deref(),
            Some("-----BEGIN PRIVATE KEY-----\n...")
        );
        assert_eq!(context.signing_algorithm.as_deref(), Some("ES256"));
        assert_eq!(context.idp_client_id.as_deref(), Some("idp-cid"));
        assert_eq!(context.idp_client_secret.as_deref(), Some("idp-csec"));
        assert_eq!(context.idp_id_token.as_deref(), Some("id-tok"));
        assert_eq!(context.idp_refresh_token.as_deref(), Some("ref-tok"));
        assert_eq!(context.idp_issuer.as_deref(), Some("http://127.0.0.1:9000"));
        assert_eq!(
            context.idp_token_endpoint.as_deref(),
            Some("http://127.0.0.1:9000/token")
        );
        assert_eq!(context.valid_jwt.as_deref(), Some("eyJ.valid.sig"));
        assert_eq!(context.wrong_audience_jwt.as_deref(), Some("eyJ.wrong.sig"));
        assert_eq!(context.expired_jwt.as_deref(), Some("eyJ.expired.sig"));
    }
}
