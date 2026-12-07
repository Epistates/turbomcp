//! An HTTP server that only answers callers holding an OAuth access token.
//!
//! The server is an OAuth 2.1 *resource server*: it verifies the bearer
//! token on every request (signature against the authorization server's
//! JWKS, `aud` bound to this endpoint, `iss`, `exp`) and publishes the RFC
//! 9728 metadata that tells clients where to get a token. A request without
//! one is answered `401` with a `WWW-Authenticate` challenge pointing there.
//! A tool can ask for more than a valid token: `#[tool(scopes(…))]`.
//!
//! Point it at your authorization server (Keycloak, Auth0, Entra ID, …):
//!
//! ```text
//! MCP_ISSUER=https://auth.example.com/realms/mcp \
//! MCP_JWKS_URL=https://auth.example.com/realms/mcp/protocol/openid-connect/certs \
//! cargo run -p turbomcp --example http_auth --features "http auth-jwks"
//! ```
//!
//! Tokens must be issued for the resource `http://127.0.0.1:8080/mcp`
//! (RFC 8707 `resource`, which becomes the `aud` claim).

use std::sync::Arc;
use std::time::Duration;

use turbomcp::CancellationToken;
use turbomcp::auth::{HttpJwks, JwtValidator, ResourceMetadata, ResourceServer};
use turbomcp::http::{Http, HttpConfig};
use turbomcp::prelude::*;

const ADDR: &str = "127.0.0.1:8080";

#[derive(Clone)]
struct Notes;

#[server(name = "notes", version = "1.0.0")]
impl Notes {
    /// Who the token says the caller is.
    #[tool]
    async fn whoami(&self, ctx: &CallToolContext) -> String {
        ctx.base
            .identity
            .subject()
            .unwrap_or("anonymous")
            .to_owned()
    }

    /// Delete a note. The token must also grant `notes:write`; without it
    /// the client gets a `403` naming the scope, and can ask the user for it.
    #[tool(scopes("notes:write"))]
    async fn delete_note(&self, id: String) -> String {
        format!("deleted {id}")
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (Ok(issuer), Ok(jwks_url)) = (std::env::var("MCP_ISSUER"), std::env::var("MCP_JWKS_URL"))
    else {
        eprintln!(
            "set MCP_ISSUER (your authorization server's issuer) and MCP_JWKS_URL (its JWKS)"
        );
        std::process::exit(2);
    };

    // The endpoint's canonical URI is both the token audience and the
    // `resource` the metadata advertises.
    let resource = format!("http://{ADDR}/mcp");
    let metadata_url = format!("http://{ADDR}/.well-known/oauth-protected-resource/mcp");

    // Keys are fetched on first use and cached for five minutes; a token
    // signed by a key the cache hasn't seen triggers a refetch.
    let validator = JwtValidator::new(
        HttpJwks::new(jwks_url, Duration::from_secs(300)),
        resource.clone(),
        issuer.clone(),
    );
    let authenticator = ResourceServer::new(
        validator,
        ResourceMetadata::new(resource, [issuer]).with_scopes_supported(["notes:write"]),
        metadata_url,
    );

    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        stop.cancel();
    });
    eprintln!("MCP at http://{ADDR}/mcp, bearer tokens required (ctrl-c to stop)");
    Notes
        .into_server()
        .serve(
            Http::bind(ADDR.parse()?).with_config(
                HttpConfig::new()
                    .with_authenticator(Arc::new(authenticator))
                    .with_shutdown(shutdown),
            ),
        )
        .await?;
    Ok(())
}
