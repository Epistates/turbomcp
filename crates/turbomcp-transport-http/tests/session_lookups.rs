//! How often a legacy request reads the session store. With a store across
//! the network (Redis, say), each read is a round trip.

#![cfg(feature = "http-server")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tower::ServiceExt;
use turbomcp_core::{Implementation, ProtocolVersion, SessionId};
use turbomcp_server::{
    ExpiredSession, McpServerCore, MethodRouter, Server, ServerConfig, SessionBackend,
    SessionError, SessionState, SessionStore, VersionDispatcher,
};
use turbomcp_transport_http::{HttpConfig, service};

#[derive(Clone)]
struct Plain;

impl McpServerCore for Plain {
    fn server_info(&self) -> Implementation {
        Implementation::new("plain", "0.1.0")
    }
}

/// The bundled store, counting its reads.
struct Counting {
    store: SessionStore,
    reads: AtomicUsize,
}

#[async_trait::async_trait]
impl SessionBackend for Counting {
    async fn insert(&self, id: &SessionId, state: SessionState) -> Result<(), SessionError> {
        SessionBackend::insert(&self.store, id, state).await
    }

    async fn get(&self, id: &SessionId) -> Result<Option<Arc<SessionState>>, SessionError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        SessionBackend::get(&self.store, id).await
    }

    async fn update(
        &self,
        id: &SessionId,
        change: &(dyn for<'s> Fn(&'s mut SessionState) + Send + Sync),
    ) -> Result<bool, SessionError> {
        SessionBackend::update(&self.store, id, change).await
    }

    async fn remove(&self, id: &SessionId) -> Result<Option<Arc<SessionState>>, SessionError> {
        SessionBackend::remove(&self.store, id).await
    }

    async fn sweep_expired(&self) -> Result<Vec<ExpiredSession>, SessionError> {
        SessionBackend::sweep_expired(&self.store).await
    }

    async fn peek_owner_and_version(
        &self,
        id: &SessionId,
    ) -> Result<Option<(Option<String>, ProtocolVersion)>, SessionError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        SessionBackend::peek_owner_and_version(&self.store, id).await
    }
}

fn post(body: &Value, session: Option<&str>) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(session) = session {
        request = request
            .header("mcp-session-id", session)
            .header("mcp-protocol-version", "2025-11-25");
    }
    request.body(Body::from(body.to_string())).unwrap()
}

/// A request on a session reads the store twice: the owner (without
/// refreshing the session, so a stranger's probe keeps nothing alive), then
/// the session itself, which the request carries to its handler. Checking
/// the owner, looking up the negotiated version and the request's own read
/// took four.
#[tokio::test]
async fn a_request_on_a_session_reads_the_store_twice() {
    let backend = Arc::new(Counting {
        store: SessionStore::default(),
        reads: AtomicUsize::new(0),
    });
    let dispatcher = VersionDispatcher::with_config(
        Plain,
        MethodRouter::new(),
        ServerConfig::new().with_session_backend(Arc::clone(&backend) as Arc<dyn SessionBackend>),
    );
    let app = service(Server::new(dispatcher), HttpConfig::new());
    let init = json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "c", "version": "1" },
        }
    });
    let resp = app.clone().oneshot(post(&init, None)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let sid = resp.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();

    backend.reads.store(0, Ordering::SeqCst);
    let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
    let resp = app.clone().oneshot(post(&ping, Some(&sid))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(backend.reads.load(Ordering::SeqCst), 2);
}
