#![no_main]
//! Untrusted auth input parsers: `WWW-Authenticate` Bearer challenges, OAuth
//! redirect callback query strings, JWKS documents, RFC 9728 / RFC 8414
//! metadata JSON, `NetworkPolicy::validate_url`, JWT bearer parsing, and scope
//! matching. None may panic on arbitrary peer input.

use libfuzzer_sys::fuzz_target;
use turbomcp_auth::client::{
    AuthorizationServerMetadata, CallbackParams, ProtectedResourceMetadata, parse_bearer_challenge,
    parse_bearer_challenges,
};
use turbomcp_auth::{BearerValidator, JwtValidator, NetworkPolicy, ResourceMetadata, StaticJwks};
use turbomcp_core::scopes::{ImpliedScopes, PrefixHierarchy, ScopeHierarchy};

fuzz_target!(|input: (String, String, Vec<u8>)| {
    let (header_or_url, token_or_query, json_bytes) = input;

    let _ = parse_bearer_challenge(&header_or_url);
    let _ = parse_bearer_challenges([header_or_url.as_str(), token_or_query.as_str()]);
    let _ = CallbackParams::from_query(&token_or_query);

    let _ = NetworkPolicy::public_only().validate_url(&header_or_url);
    let _ = NetworkPolicy::default().validate_url(&header_or_url);

    let _ = serde_json::from_slice::<ResourceMetadata>(&json_bytes);
    let _ = serde_json::from_slice::<ProtectedResourceMetadata>(&json_bytes);
    let _ = serde_json::from_slice::<AuthorizationServerMetadata>(&json_bytes);
    if let Ok(text) = std::str::from_utf8(&json_bytes) {
        let _ = StaticJwks::from_json(text);
    }

    let jwks = StaticJwks::from_json(r#"{"keys":[]}"#).expect("empty JWKS");
    let validator = JwtValidator::new(jwks, "https://mcp.example", "https://auth.example");
    let _ = futures::executor::block_on(validator.validate(&token_or_query));

    let prefix = PrefixHierarchy::new(':');
    let _ = prefix.implies(&header_or_url, &token_or_query);
    let implied = ImpliedScopes::new().implies(header_or_url.clone(), [token_or_query.clone()]);
    let _ = ScopeHierarchy::implies(&implied, &header_or_url, &token_or_query);
});
