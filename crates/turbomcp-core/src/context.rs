//! [`RequestContext`] — read-only metadata about who/where/when, plus the
//! cross-version-stable neutral types it carries.
//!
//! `RequestContext` is *pure metadata*. MRTR fields (`request_state`,
//! `input_responses`) live in the typed request body, not here.
//! Version-specific negotiated capabilities are injected via [`Extensions`] by
//! the service-layer negotiation/legacy adapter rather than typed into core —
//! this keeps `turbomcp-core` the bottom layer with no dependency on
//! `turbomcp-protocol` (a version-specific `ClientCapabilities` type here
//! would invert the layering).

use crate::{CancellationToken, Icon, Identity, ProtocolVersion, RequestId};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::{Any, TypeId};
use core::fmt;
use serde_json::{Map, Value};

/// Server/client implementation identity (`Implementation` in the spec).
///
/// Neutral-safe: evolves additively across versions. Unknown fields are
/// preserved in `extra` for forward compatibility.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct Implementation {
    /// Programmatic name (e.g. `"my-server"`).
    pub name: String,
    /// Human-friendly title, if provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Version string.
    pub version: String,
    /// What it does (`2025-11-25` onwards).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Its homepage (`websiteUrl`, `2025-11-25` onwards).
    #[serde(
        rename = "websiteUrl",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub website_url: Option<String>,
    /// Icons a client can show for it (`2025-11-25` onwards).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub icons: Vec<Icon>,
    /// Any additional fields present on the wire (forward compatibility).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Implementation {
    /// Construct an [`Implementation`].
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            title: None,
            version: version.into(),
            description: None,
            website_url: None,
            icons: Vec::new(),
            extra: Map::new(),
        }
    }

    /// Set the human-friendly title (builder style).
    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Set the `description` (`2025-11-25` onwards; builder style).
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the `websiteUrl` (`2025-11-25` onwards; builder style).
    #[must_use]
    pub fn with_website_url(mut self, url: impl Into<String>) -> Self {
        self.website_url = Some(url.into());
        self
    }

    /// Add an icon (`2025-11-25` onwards; builder style).
    #[must_use]
    pub fn with_icon(mut self, icon: Icon) -> Self {
        self.icons.push(icon);
        self
    }
}

/// MCP logging severity (`LoggingLevel`). Stable across versions.
///
/// Variants are declared in ascending RFC 5424 severity, so `Ord` compares
/// severity: a client-requested minimum of `Info` admits `level >= Info`.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    /// Debug-level detail.
    Debug,
    /// Informational.
    Info,
    /// Normal but significant.
    Notice,
    /// Warning.
    Warning,
    /// Error.
    Error,
    /// Critical.
    Critical,
    /// Action must be taken immediately.
    Alert,
    /// System is unusable.
    Emergency,
}

impl LogLevel {
    /// The lowercase wire name of this logging level.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Notice => "notice",
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Critical => "critical",
            Self::Alert => "alert",
            Self::Emergency => "emergency",
        }
    }
}

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// W3C Trace Context, extracted from `_meta` (or HTTP headers on legacy).
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct TraceContext {
    /// `traceparent` header value.
    pub traceparent: String,
    /// `tracestate` header value, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracestate: Option<String>,
    /// `baggage` header value, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baggage: Option<String>,
}

impl TraceContext {
    /// Construct a [`TraceContext`] carrying a W3C `traceparent` header.
    #[must_use]
    pub fn new(traceparent: impl Into<String>) -> Self {
        Self {
            traceparent: traceparent.into(),
            tracestate: None,
            baggage: None,
        }
    }

    /// Attach a W3C `tracestate` header.
    #[must_use]
    pub fn with_tracestate(mut self, tracestate: impl Into<String>) -> Self {
        self.tracestate = Some(tracestate.into());
        self
    }

    /// Attach a W3C `baggage` header.
    #[must_use]
    pub fn with_baggage(mut self, baggage: impl Into<String>) -> Self {
        self.baggage = Some(baggage.into());
        self
    }
}

type ExtensionEntry = (TypeId, Arc<dyn Any + Send + Sync>);
type LocalEntry = (TypeId, Option<Arc<dyn Any + Send + Sync>>);

/// A type-map for typed facts that travel beside a message: what the transport
/// knows about a request (who sent it, which connection and session it rode,
/// where replies go) and anything middleware adds.
///
/// A client can't write to it. Facts that used to ride in reserved `_meta` keys
/// had to be stripped from every inbound message first, or a client could
/// forge them; a Rust type-map has no wire form to forge.
///
/// Empty maps do not allocate. Stored internally as an immutable shared base
/// layer (populated by [`freeze`](Self::freeze) / [`into_shared`](Self::into_shared))
/// plus a per-request local overlay, so cloning shared connection facts and
/// inserting per-request middleware entries never copies or reallocates the
/// shared layer. Values are stored behind `Arc`, so `T` itself need not be
/// `Clone`.
#[derive(Clone, Default)]
pub struct Extensions {
    /// Immutable shared base layer (connection/session facts). Never cloned
    /// via `Arc::make_mut` on per-request `insert` or `remove`.
    shared: Option<Arc<Vec<ExtensionEntry>>>,
    /// Per-request mutable overlay. Overrides `shared` on type match; `None`
    /// is a tombstone hiding an entry present in `shared`.
    local: Vec<LocalEntry>,
}

impl Extensions {
    /// Create an empty type-map (zero heap allocation).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            shared: None,
            local: Vec::new(),
        }
    }

    /// Move all current entries into the immutable shared layer so subsequent
    /// clones and per-request [`insert`](Self::insert)s share these entries
    /// without copying or reallocating them.
    pub fn freeze(&mut self) {
        if self.local.is_empty() {
            if self.shared.as_ref().is_some_and(|s| s.is_empty()) {
                self.shared = None;
            }
            return;
        }
        let mut merged = Vec::with_capacity(self.len());
        if let Some(shared) = &self.shared {
            for (id, val) in shared.iter() {
                if !self.local.iter().any(|(k, _)| k == id) {
                    merged.push((*id, Arc::clone(val)));
                }
            }
        }
        for (id, slot) in self.local.drain(..) {
            if let Some(val) = slot {
                merged.push((id, val));
            }
        }
        self.shared = if merged.is_empty() {
            None
        } else {
            Some(Arc::new(merged))
        };
    }

    /// Builder form of [`freeze`](Self::freeze): returns an `Extensions` whose
    /// entries live in the immutable shared layer.
    #[must_use]
    pub fn into_shared(mut self) -> Self {
        self.freeze();
        self
    }

    /// Insert a value, replacing any previous value of the same type.
    pub fn insert<T: Any + Send + Sync>(&mut self, val: T) {
        let id = TypeId::of::<T>();
        let boxed: Arc<dyn Any + Send + Sync> = Arc::new(val);
        if let Some((_, slot)) = self.local.iter_mut().find(|(k, _)| *k == id) {
            *slot = Some(boxed);
        } else {
            self.local.push((id, Some(boxed)));
        }
    }

    /// Builder form of [`insert`](Self::insert).
    #[must_use]
    pub fn with<T: Any + Send + Sync>(mut self, val: T) -> Self {
        self.insert(val);
        self
    }

    /// Get a shared reference to a value of type `T`, if present.
    #[must_use]
    pub fn get<T: Any + Send + Sync>(&self) -> Option<&T> {
        let id = TypeId::of::<T>();
        if let Some((_, slot)) = self.local.iter().find(|(k, _)| *k == id) {
            return slot.as_deref().and_then(|b| b.downcast_ref::<T>());
        }
        self.shared
            .as_ref()?
            .iter()
            .find(|(k, _)| *k == id)
            .and_then(|(_, b)| b.downcast_ref::<T>())
    }

    /// Remove the value of type `T`, returning whether there was one.
    pub fn remove<T: Any + Send + Sync>(&mut self) -> bool {
        let id = TypeId::of::<T>();
        let in_shared = self
            .shared
            .as_ref()
            .is_some_and(|m| m.iter().any(|(k, _)| *k == id));
        if let Some(pos) = self.local.iter().position(|(k, _)| *k == id) {
            let was_present = self.local[pos].1.is_some();
            if in_shared {
                self.local[pos].1 = None;
            } else {
                self.local.swap_remove(pos);
            }
            return was_present;
        }
        if in_shared {
            self.local.push((id, None));
            true
        } else {
            false
        }
    }

    /// Whether a value of type `T` is present.
    #[must_use]
    pub fn contains<T: Any + Send + Sync>(&self) -> bool {
        let id = TypeId::of::<T>();
        if let Some((_, slot)) = self.local.iter().find(|(k, _)| *k == id) {
            return slot.is_some();
        }
        self.shared
            .as_ref()
            .is_some_and(|m| m.iter().any(|(k, _)| *k == id))
    }

    fn insert_arc(&mut self, key: TypeId, value: Arc<dyn Any + Send + Sync>) {
        if let Some((_, slot)) = self.local.iter_mut().find(|(k, _)| *k == key) {
            *slot = Some(value);
        } else {
            self.local.push((key, Some(value)));
        }
    }

    /// Copy every value from `other` in, replacing values of the same type.
    pub fn extend(&mut self, other: &Self) {
        if other.is_empty() {
            return;
        }
        if self.shared.is_none() && self.local.is_empty() {
            self.shared = other.shared.clone();
            self.local = other.local.clone();
            return;
        }
        if self.local.is_empty()
            && other.local.is_empty()
            && let (Some(a), Some(b)) = (&self.shared, &other.shared)
            && Arc::ptr_eq(a, b)
        {
            return;
        }
        if let Some(other_shared) = &other.shared {
            for (key, value) in other_shared.iter() {
                if !other.local.iter().any(|(k, _)| k == key) {
                    self.insert_arc(*key, Arc::clone(value));
                }
            }
        }
        for (key, slot) in &other.local {
            if let Some(value) = slot {
                self.insert_arc(*key, Arc::clone(value));
            }
        }
    }

    /// Number of stored values.
    #[must_use]
    pub fn len(&self) -> usize {
        let Some(shared) = &self.shared else {
            return self.local.len();
        };
        let mut count = shared.len();
        for (id, slot) in &self.local {
            let in_shared = shared.iter().any(|(k, _)| k == id);
            match (in_shared, slot.is_some()) {
                (true, false) => count -= 1,
                (false, true) => count += 1,
                (true, true) | (false, false) => {}
            }
        }
        count
    }

    /// Whether the map is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl fmt::Debug for Extensions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Extensions")
            .field("len", &self.len())
            .finish()
    }
}

/// Read-only metadata about a single request.
///
/// `#[non_exhaustive]`: construct via [`RequestContext::new`] + the `with_*`
/// builders, [`RequestContext::default`], or [`RequestContext::test_default`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RequestContext {
    /// Negotiated/declared protocol version for this request.
    pub protocol_version: ProtocolVersion,
    /// The JSON-RPC `id` of the request this context serves, for audit logs
    /// and correlation. `None` for a context built outside a request (a
    /// notification, a preflight, a test).
    ///
    /// The client picks it, so it's unique only among that client's
    /// in-flight requests, not across clients or over time. On `2026-07-28`
    /// each input round is a new request with its own `id`, and a tool that
    /// becomes a task keeps the `id` of the request that created it.
    pub request_id: Option<RequestId>,
    /// Client implementation identity, if known. Shared, not copied, by
    /// every clone of the context.
    pub client_info: Option<Arc<Implementation>>,
    /// Raw advertised client capabilities (version-specific typed access is
    /// provided one layer up via per-RPC context types / [`Extensions`]).
    /// Shared, not copied, by every clone of the context.
    pub client_capabilities: Option<Arc<Value>>,
    /// Requested logging level, if set.
    pub log_level: Option<LogLevel>,
    /// W3C trace context, if present.
    pub trace_context: Option<TraceContext>,
    /// Who made the request.
    pub identity: Identity,
    /// Per-request cancellation; always present, fresh per request.
    pub cancellation: CancellationToken,
    /// `_meta` keys not consumed by the framework (echoed on responses).
    pub propagated_meta: Map<String, Value>,
    /// Typed facts from the transport and middleware: the connection and
    /// session the request rode, where server-initiated messages go, and
    /// anything a layer added. See [`crate::envelope`].
    pub extensions: Extensions,
}

impl RequestContext {
    /// Whether the caller holds every scope in `required` (`true` if the
    /// requirement is empty), under the scope hierarchy the request's
    /// authenticator declared ([`ScopeRules`](crate::ScopeRules)): "a broader
    /// scope implies narrower ones". Without one, scopes match exactly.
    #[must_use]
    pub fn has_scopes(&self, required: &[&str]) -> bool {
        if required.is_empty() {
            return true;
        }
        let rules = self.extensions.get::<crate::ScopeRules>();
        crate::scopes::satisfies_claims(
            rules.map(|r| r.0.as_ref()),
            |claim| self.identity.claim(claim),
            required,
        )
    }

    /// Create a context for the given protocol version with default everything
    /// else (anonymous identity, fresh cancellation token, empty maps).
    #[must_use]
    pub fn new(protocol_version: ProtocolVersion) -> Self {
        Self {
            protocol_version,
            request_id: None,
            client_info: None,
            client_capabilities: None,
            log_level: None,
            trace_context: None,
            identity: Identity::Anonymous,
            cancellation: CancellationToken::new(),
            propagated_meta: Map::new(),
            extensions: Extensions::new(),
        }
    }

    /// Builder: set the JSON-RPC `id` of the request this context serves.
    #[must_use]
    pub fn with_request_id(mut self, id: RequestId) -> Self {
        self.request_id = Some(id);
        self
    }

    /// Builder: set the identity.
    #[must_use]
    pub fn with_identity(mut self, identity: Identity) -> Self {
        self.identity = identity;
        self
    }

    /// Builder: set the client implementation identity.
    #[must_use]
    pub fn with_client_info(mut self, info: impl Into<Arc<Implementation>>) -> Self {
        self.client_info = Some(info.into());
        self
    }

    /// Builder: set the trace context.
    #[must_use]
    pub fn with_trace_context(mut self, tc: TraceContext) -> Self {
        self.trace_context = Some(tc);
        self
    }

    /// Builder: set the propagated `_meta` map.
    #[must_use]
    pub fn with_propagated_meta(mut self, meta: Map<String, Value>) -> Self {
        self.propagated_meta = meta;
        self
    }

    /// Builder: set the client's capabilities as it declared them.
    #[must_use]
    pub fn with_client_capabilities(mut self, capabilities: impl Into<Arc<Value>>) -> Self {
        self.client_capabilities = Some(capabilities.into());
        self
    }

    /// Builder: set the requested logging level.
    #[must_use]
    pub fn with_log_level(mut self, level: LogLevel) -> Self {
        self.log_level = Some(level);
        self
    }

    /// Builder: set the per-request cancellation token.
    #[must_use]
    pub fn with_cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = cancellation;
        self
    }

    /// Builder: set the request extensions map.
    #[must_use]
    pub fn with_extensions(mut self, extensions: Extensions) -> Self {
        self.extensions = extensions;
        self
    }

    /// Whether the client declared extension `id` (`capabilities.extensions`,
    /// SEP-2133) for this request: per request on `2026-07-28`, in
    /// `initialize` on the stateful revisions. A server tailors what it
    /// sends on this, as Apps does with `io.modelcontextprotocol/ui`.
    #[must_use]
    pub fn supports_extension(&self, id: &str) -> bool {
        self.client_capabilities
            .as_ref()
            .and_then(|caps| caps.get("extensions"))
            .and_then(Value::as_object)
            .and_then(|extensions| extensions.get(id))
            .is_some_and(Value::is_object)
    }

    /// A default context for downstream handler unit tests.
    ///
    /// Equivalent to [`RequestContext::default`].
    #[must_use]
    pub fn test_default() -> Self {
        Self::new(ProtocolVersion::LATEST)
    }
}

impl Default for RequestContext {
    fn default() -> Self {
        Self::new(ProtocolVersion::LATEST)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extensions_typed_roundtrip() {
        #[derive(Debug, PartialEq)]
        struct Tenant(u32);
        let mut ext = Extensions::new();
        ext.insert(Tenant(42));
        assert_eq!(ext.get::<Tenant>(), Some(&Tenant(42)));
        ext.insert(Tenant(7));
        assert_eq!(ext.get::<Tenant>(), Some(&Tenant(7)), "insert replaces");
        assert!(ext.remove::<Tenant>());
        assert!(!ext.remove::<Tenant>());
        assert!(ext.is_empty());
    }

    /// A clone keeps every value (the old map came back empty, so a cloned
    /// context silently lost what the transport put there), and writing to
    /// one copy leaves the other alone.
    #[test]
    fn a_clone_keeps_its_values_and_writes_are_private() {
        #[derive(Debug, PartialEq)]
        struct Session(&'static str);
        #[derive(Debug, PartialEq)]
        struct Extra(u8);
        let original = Extensions::new().with(Session("s-1"));
        let mut copy = original.clone();
        assert_eq!(copy.get::<Session>(), Some(&Session("s-1")));
        copy.insert(Extra(1));
        assert!(original.get::<Extra>().is_none());
        assert_eq!(copy.len(), 2);

        let mut merged = Extensions::new().with(Session("s-2"));
        merged.extend(&original);
        assert_eq!(merged.get::<Session>(), Some(&Session("s-1")));
    }

    #[test]
    fn shared_layer_is_never_cloned_or_reallocated_on_per_request_insert_or_remove() {
        #[derive(Debug, PartialEq)]
        struct Conn(u64);
        #[derive(Debug, PartialEq)]
        struct Session(&'static str);
        #[derive(Debug, PartialEq)]
        struct RequestTag(u32);

        let base = Extensions::new()
            .with(Conn(1))
            .with(Session("s-1"))
            .into_shared();
        let base_arc = base.shared.as_ref().expect("frozen into shared layer");
        let base_conn_ptr: *const Conn = base.get::<Conn>().unwrap();

        let mut req = base.clone();
        assert_eq!(req.local.capacity(), 0, "clone allocates no local buffer");
        assert!(Arc::ptr_eq(base_arc, req.shared.as_ref().unwrap()));
        assert_eq!(Arc::strong_count(base_arc), 2);

        // Per-request insert never clones or reallocates the shared layer.
        req.insert(RequestTag(99));
        assert!(Arc::ptr_eq(base_arc, req.shared.as_ref().unwrap()));
        assert_eq!(Arc::strong_count(base_arc), 2);
        assert!(core::ptr::eq(base_conn_ptr, req.get::<Conn>().unwrap()));
        assert_eq!(req.get::<RequestTag>(), Some(&RequestTag(99)));
        assert_eq!(req.len(), 3);
        assert!(base.get::<RequestTag>().is_none());

        // Overriding a shared entry shadows it in local without touching shared.
        req.insert(Conn(2));
        assert!(Arc::ptr_eq(base_arc, req.shared.as_ref().unwrap()));
        assert_eq!(req.get::<Conn>(), Some(&Conn(2)));
        assert_eq!(base.get::<Conn>(), Some(&Conn(1)));
        assert_eq!(req.len(), 3);

        // Removing a shared entry tombstones locally without touching shared.
        assert!(req.remove::<Session>());
        assert!(!req.remove::<Session>());
        assert!(Arc::ptr_eq(base_arc, req.shared.as_ref().unwrap()));
        assert!(!req.contains::<Session>());
        assert_eq!(req.get::<Session>(), None);
        assert_eq!(req.len(), 2);
        assert_eq!(base.get::<Session>(), Some(&Session("s-1")));

        // Extending from an Extensions with tombstones skips removed entries.
        let mut target = Extensions::new().with(Session("keep"));
        target.extend(&req);
        assert_eq!(target.get::<Session>(), Some(&Session("keep")));
        assert_eq!(target.get::<Conn>(), Some(&Conn(2)));
        assert_eq!(target.get::<RequestTag>(), Some(&RequestTag(99)));
        assert_eq!(target.len(), 3);

        // Re-inserting a tombstoned key and freezing produces a clean shared layer.
        req.insert(Session("s-2"));
        assert_eq!(req.get::<Session>(), Some(&Session("s-2")));
        assert_eq!(req.len(), 3);
        req.freeze();
        assert!(req.local.is_empty());
        assert_eq!(req.len(), 3);
        assert_eq!(req.get::<Conn>(), Some(&Conn(2)));
        assert_eq!(req.get::<Session>(), Some(&Session("s-2")));
        assert_eq!(req.get::<RequestTag>(), Some(&RequestTag(99)));
    }

    #[test]
    fn context_builders_set_fields() {
        let tc = TraceContext {
            traceparent: "00-abc-def-01".into(),
            tracestate: None,
            baggage: None,
        };
        let ctx = RequestContext::new(ProtocolVersion::V2025_11_25)
            .with_trace_context(tc.clone())
            .with_client_info(Implementation::new("c", "1.0"));
        assert_eq!(ctx.trace_context, Some(tc));
        assert_eq!(ctx.client_info.as_ref().unwrap().name, "c");
    }

    #[test]
    fn implementation_reads_spec_fields_and_keeps_unknown_ones() {
        let json = json!({
            "name": "s",
            "version": "1.0",
            "websiteUrl": "https://x",
            "icons": [{"src": "https://x/i.png", "theme": "dark"}],
            "com.example/flavor": "mint",
        });
        let imp: Implementation = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(imp.name, "s");
        assert_eq!(imp.website_url.as_deref(), Some("https://x"));
        assert_eq!(imp.icons[0].theme, Some(crate::IconTheme::Dark));
        assert_eq!(imp.extra.get("com.example/flavor").unwrap(), &json!("mint"));
        assert!(!imp.extra.contains_key("websiteUrl"));
        assert_eq!(serde_json::to_value(&imp).unwrap(), json);
    }

    #[test]
    fn test_default_constructs() {
        let ctx = RequestContext::test_default();
        assert_eq!(ctx.protocol_version, ProtocolVersion::LATEST);
        assert!(!ctx.identity.is_authenticated());
        assert!(!ctx.cancellation.is_cancelled());
    }
}
