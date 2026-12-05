use super::*;

// ---- roots (`roots/list`) ------------------------------------------------------

/// A filesystem boundary the client exposes to the server.
///
/// "This **MUST** be a `file://` URI" — the one shape rule the roots spec
/// states, and the reason parsing goes through [`Root::from_wire`] rather than
/// a bare deserialize: a root is a *permission* statement, so a server that
/// accepted `https://…` or a bare path would be acting on a boundary the
/// client never drew.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Root {
    /// The root's `file://` URI.
    pub uri: String,
    /// Optional human-readable name.
    pub name: Option<String>,
    /// Arbitrary `_meta`. Empty = absent on the wire.
    pub meta: Map<String, Value>,
    /// Keys no revision defines on a root, carried through so a gateway
    /// relays them; a key a revision declares is never written from here.
    pub extra: Map<String, Value>,
}

impl Root {
    /// A root at `uri`, which must be a `file://` URI — anything else is
    /// `None`, because there is no sound way to interpret it.
    pub fn new(uri: impl Into<String>) -> Option<Self> {
        let uri = uri.into();
        // Schemes are case-insensitive (RFC 3986 §3.1): `FILE:///x` is a file URI.
        let rest = uri
            .get(..7)
            .filter(|scheme| scheme.eq_ignore_ascii_case("file://"))
            .map(|_| &uri[7..])?;
        if rest.is_empty()
            || uri.bytes().any(|b| b <= 0x20 || b == 0x7f)
            || rest.split('/').any(|seg| seg == "..")
        {
            return None;
        }
        Some(Self {
            uri,
            name: None,
            meta: Map::new(),
            extra: Map::new(),
        })
    }

    /// Set the display name (builder style).
    #[must_use]
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Parse one wire root, rejecting a non-`file://` URI.
    #[must_use]
    pub fn from_wire(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let root = Self::new(obj.get("uri")?.as_str()?)?;
        Some(Self {
            name: obj.get("name").and_then(Value::as_str).map(Into::into),
            meta: obj
                .get("_meta")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            extra: read_extra(obj, declared!(Root)),
            ..root
        })
    }

    /// Render one root for `version`.
    #[must_use]
    pub fn to_wire(&self, version: &ProtocolVersion) -> Value {
        let mut out = Map::new();
        out.insert("uri".into(), Value::String(self.uri.clone()));
        if let Some(n) = &self.name {
            out.insert("name".into(), Value::String(n.clone()));
        }
        if !self.meta.is_empty() {
            out.insert("_meta".into(), Value::Object(self.meta.clone()));
        }
        write_extra(&mut out, &self.extra, declared!(Root, version));
        Value::Object(out)
    }
}

/// Result of `roots/list`: the filesystem boundaries a client exposes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ListRootsResult {
    /// The roots.
    pub roots: Vec<Root>,
    /// Arbitrary `_meta`. Empty = absent on the wire.
    pub meta: Map<String, Value>,
    /// Top-level keys no revision defines, carried through so a gateway
    /// relays them; a key a revision declares is never written from here.
    pub extra: Map<String, Value>,
}

impl ListRootsResult {
    /// A result listing `roots`.
    #[must_use]
    pub fn new(roots: Vec<Root>) -> Self {
        Self {
            roots,
            meta: Map::new(),
            extra: Map::new(),
        }
    }

    /// Add one `_meta` entry (builder style).
    #[must_use]
    pub fn with_meta_entry(mut self, key: impl Into<String>, value: Value) -> Self {
        self.meta.insert(key.into(), value);
        self
    }

    /// Parse a client's answer, dropping entries that are not `file://`
    /// roots. Dropping rather than failing is deliberate: one malformed root
    /// should not cost the handler the roots the client got right.
    #[must_use]
    pub fn from_wire(value: &Value) -> Self {
        let Some(obj) = value.as_object() else {
            return Self::default();
        };
        Self {
            roots: obj
                .get("roots")
                .and_then(Value::as_array)
                .map(|roots| roots.iter().filter_map(Root::from_wire).collect())
                .unwrap_or_default(),
            meta: obj
                .get("_meta")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            extra: read_extra(obj, declared!(ListRootsResult)),
        }
    }

    /// Render for `version`.
    #[must_use]
    pub fn to_wire(&self, version: &ProtocolVersion) -> Value {
        let mut out = Map::new();
        out.insert(
            "roots".into(),
            Value::Array(self.roots.iter().map(|r| r.to_wire(version)).collect()),
        );
        if !self.meta.is_empty() {
            out.insert("_meta".into(), Value::Object(self.meta.clone()));
        }
        write_extra(&mut out, &self.extra, declared!(ListRootsResult, version));
        Value::Object(out)
    }
}

impl From<Vec<Root>> for ListRootsResult {
    fn from(roots: Vec<Root>) -> Self {
        Self::new(roots)
    }
}
