//! What the dispatch benchmarks measure, shared by the wall-clock
//! (`dispatch`) and instruction-count (`dispatch_instructions`) benches so
//! the two always run the same server on the same requests.

use serde_json::json;
use turbomcp::prelude::*;
use turbomcp::{Identity, JsonRpcRequest, Params};

/// A tool input the size real servers' run to: thirty described fields.
#[derive(serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)]
struct Wide {
    /// The first field, described the way real tools describe theirs.
    f00: Option<String>,
    /// A field. Its description is a sentence long, like most.
    f01: Option<String>,
    /// A field. Its description is a sentence long, like most.
    f02: Option<String>,
    /// A field. Its description is a sentence long, like most.
    f03: Option<String>,
    /// A field. Its description is a sentence long, like most.
    f04: Option<String>,
    /// A field. Its description is a sentence long, like most.
    f05: Option<String>,
    /// A field. Its description is a sentence long, like most.
    f06: Option<String>,
    /// A field. Its description is a sentence long, like most.
    f07: Option<String>,
    /// A field. Its description is a sentence long, like most.
    f08: Option<String>,
    /// A field. Its description is a sentence long, like most.
    f09: Option<String>,
    /// A field. Its description is a sentence long, like most.
    f10: Option<u32>,
    /// A field. Its description is a sentence long, like most.
    f11: Option<u32>,
    /// A field. Its description is a sentence long, like most.
    f12: Option<u32>,
    /// A field. Its description is a sentence long, like most.
    f13: Option<u32>,
    /// A field. Its description is a sentence long, like most.
    f14: Option<u32>,
    /// A field. Its description is a sentence long, like most.
    f15: Option<bool>,
    /// A field. Its description is a sentence long, like most.
    f16: Option<bool>,
    /// A field. Its description is a sentence long, like most.
    f17: Option<bool>,
    /// A field. Its description is a sentence long, like most.
    f18: Option<bool>,
    /// A field. Its description is a sentence long, like most.
    f19: Option<bool>,
    /// A field. Its description is a sentence long, like most.
    f20: Option<Vec<String>>,
    /// A field. Its description is a sentence long, like most.
    f21: Option<Vec<String>>,
    /// A field. Its description is a sentence long, like most.
    f22: Option<Vec<String>>,
    /// A field. Its description is a sentence long, like most.
    f23: Option<Vec<String>>,
    /// A field. Its description is a sentence long, like most.
    f24: Option<Vec<String>>,
    /// A field. Its description is a sentence long, like most.
    f25: Option<f64>,
    /// A field. Its description is a sentence long, like most.
    f26: Option<f64>,
    /// A field. Its description is a sentence long, like most.
    f27: Option<f64>,
    /// A field. Its description is a sentence long, like most.
    f28: Option<f64>,
    /// A field. Its description is a sentence long, like most.
    f29: Option<f64>,
    /// The one required field.
    id: String,
}

#[derive(Clone)]
pub struct BenchServer;

#[server(name = "bench", version = "1.0.0")]
impl BenchServer {
    /// Add two numbers.
    #[tool(description = "Add two numbers")]
    async fn add(&self, a: f64, b: f64) -> String {
        format!("{}", a + b)
    }

    /// Take a wide input.
    #[tool]
    async fn wide(&self, Params(w): Params<Wide>) -> String {
        w.id
    }
}

/// [`BenchServer`]'s wide tool on a server generic over `T`, whose tools
/// the macro can't keep in a `static` of one type.
pub struct GenericBench<T>(std::marker::PhantomData<fn() -> T>);

impl<T> Clone for GenericBench<T> {
    fn clone(&self) -> Self {
        Self(std::marker::PhantomData)
    }
}

impl<T> GenericBench<T> {
    pub fn new() -> Self {
        Self(std::marker::PhantomData)
    }
}

#[server(name = "bench-generic", version = "1.0.0")]
impl<T: 'static> GenericBench<T> {
    /// Take a wide input.
    #[tool]
    async fn wide(&self, Params(w): Params<Wide>) -> String {
        w.id
    }
}

/// A `tools/call` for `add`, stamped with the draft protocol version so it takes
/// the modern dispatch path (mirrors the macro server tests).
pub fn tools_call() -> JsonRpcRequest {
    JsonRpcRequest::new(
        1,
        "tools/call",
        Some(json!({
            "name": "add",
            "arguments": { "a": 2.0, "b": 40.0 },
            "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {} },
        })),
    )
}

/// A `tools/call` for `wide`, the tool with the large input schema.
pub fn wide_call() -> JsonRpcRequest {
    wide_call_named("wide")
}

/// [`wide_call`] by another name: the name `wide` has where it's mounted.
pub fn wide_call_named(name: &str) -> JsonRpcRequest {
    JsonRpcRequest::new(
        1,
        "tools/call",
        Some(json!({
            "name": name,
            "arguments": { "id": "x", "f00": "a", "f10": 3, "f20": ["b"] },
            "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {} },
        })),
    )
}

/// An `initialize` for the `2025-11-25` wire, from a client that says what
/// real ones say about themselves.
pub fn legacy_initialize() -> JsonRpcRequest {
    JsonRpcRequest::new(
        0,
        "initialize",
        Some(json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {
                "roots": { "listChanged": true },
                "sampling": { "context": {}, "tools": {} },
                "elicitation": { "form": {}, "url": {} },
                "experimental": { "vendor.example/feature": { "enabled": true, "modes": ["a", "b", "c"] } },
            },
            "clientInfo": {
                "name": "bench-client",
                "title": "Bench Client",
                "version": "1.2.3",
                "description": "A client whose handshake carries what real ones carry.",
                "websiteUrl": "https://client.example.com",
            },
        })),
    )
}

/// [`tools_call`] on a `2025-11-25` session: no `_meta`, the session says
/// which revision it is.
pub fn legacy_tools_call() -> JsonRpcRequest {
    JsonRpcRequest::new(
        1,
        "tools/call",
        Some(json!({ "name": "add", "arguments": { "a": 2.0, "b": 40.0 } })),
    )
}

/// A bearer identity with a realistic claim set (a few KB of JWT body),
/// which every per-request context clone used to copy.
pub fn bearer_identity() -> Identity {
    let mut claims = serde_json::Map::new();
    claims.insert("iss".into(), json!("https://auth.example.com"));
    claims.insert("sub".into(), json!("user-1234"));
    claims.insert(
        "scope".into(),
        json!("tools:read tools:write resources:read"),
    );
    for i in 0..40 {
        claims.insert(
            format!("claim_{i}"),
            json!(format!("value-{i}-{}", "x".repeat(40))),
        );
    }
    Identity::bearer("user-1234", claims)
}
