//! Compile-time contract for the facade's role-specific features.
//!
//! Each module is present only when its feature is. The `feature-contract`
//! justfile recipe compiles this target under one feature at a time, so an
//! API that leaked into the wrong feature (or a server-only feature that
//! started pulling the client) fails to build here.

#![allow(dead_code)]

#[cfg(feature = "http-client")]
mod http_client {
    async fn connect(
        builder: turbomcp::client::ClientBuilder,
    ) -> turbomcp::client::ClientResult<turbomcp::client::Client> {
        turbomcp::client::connect_http(builder, "http://127.0.0.1:1/mcp").await
    }

    #[test]
    fn exposes_the_http_client_transport_and_connect_helper() {
        let transport = turbomcp::client::HttpClientTransport::new("http://127.0.0.1:1/mcp");
        assert!(transport.is_ok());
        let _connect = connect;
    }
}

#[cfg(feature = "websocket-client")]
mod websocket_client {
    #[test]
    fn exposes_the_websocket_client_transport_and_connect_helper() {
        let _transport = turbomcp::client::WebSocketClientTransport::connect;
        let _connect = turbomcp::client::connect_websocket;
    }
}

#[cfg(feature = "http-server")]
mod http_server {
    #[test]
    fn exposes_the_http_endpoint() {
        let _config = turbomcp::http::HttpConfig::new();
        let _ = turbomcp::http::Http::bind;
    }
}

#[cfg(feature = "websocket-server")]
mod websocket_server {
    #[test]
    fn exposes_the_websocket_route() {
        let _config = turbomcp::http::HttpConfig::new()
            .with_websocket(turbomcp::http::WebSocketConfig::new("/ws"));
    }
}

#[cfg(feature = "ext-skills")]
mod skills_server {
    #[test]
    fn exposes_the_skills_extension() {
        use turbomcp::Extension;

        let catalog = turbomcp::skills::SkillCatalog::builder().build().unwrap();
        let extension = turbomcp::skills::SkillsExtension::new(catalog);
        assert_eq!(extension.id(), turbomcp::skills::EXTENSION_ID);
    }
}

#[cfg(feature = "ext-skills-client")]
mod skills_client {
    #[test]
    fn exposes_typed_discovery_and_verification() {
        let _declare = turbomcp::skills::declare;
        let _verify = turbomcp::skills::verify_file;
    }
}

#[cfg(feature = "ext-apps")]
mod apps_server {
    #[test]
    fn exposes_the_apps_extension() {
        use turbomcp::Extension;

        let extension = turbomcp::apps::AppsExtension::new();
        assert_eq!(extension.id(), turbomcp::apps::EXTENSION_ID);
    }
}

#[cfg(feature = "ext-apps-client")]
mod apps_client {
    #[test]
    fn exposes_typed_declaration_and_metadata_readers() {
        let _declare = turbomcp::apps::declare;
        let _tool_meta = turbomcp::apps::tool_meta;
    }
}

#[cfg(feature = "ext-events")]
mod events_server {
    #[test]
    fn exposes_the_events_extension() {
        use turbomcp::Extension;

        let extension = turbomcp::events::EventsExtension::builder()
            .build()
            .unwrap();
        assert_eq!(extension.id(), turbomcp::events::EXTENSION_ID);
    }
}

#[cfg(feature = "ext-events-client")]
mod events_client {
    #[test]
    fn exposes_typed_delivery_and_webhook_receiver() {
        let client = turbomcp::events::EventsClient::new();
        let _receiver = client.webhook_receiver();
    }
}

#[cfg(feature = "proxy")]
mod gateway {
    #[test]
    fn exposes_the_remote_server() {
        let _ = core::mem::size_of::<Option<turbomcp::proxy::RemoteServer>>();
    }
}

#[cfg(feature = "auth")]
mod auth_exports {
    #[test]
    fn exposes_static_token_helpers() {
        let token = turbomcp::auth::StaticToken::new("tok", "svc");
        let validator = turbomcp::auth::StaticTokenValidator::new().with_entry(token);
        let _auth = turbomcp::auth::StaticBearerAuthenticator::new(validator);
        let _floor = turbomcp::auth::numeric_date_floor;
    }
}

#[cfg(feature = "client-oauth")]
mod client_oauth_exports {
    #[test]
    fn exposes_wif_and_client_assertion_signer() {
        let _ =
            core::mem::size_of::<Option<turbomcp::auth::client::WorkloadIdentityAuthorization>>();
        let _ext_id: &str = turbomcp::auth::client::machine::EXTENSION_ID;
        fn _assert_traits<
            A: turbomcp::auth::client::WorkloadAssertionSource,
            S: turbomcp::auth::client::ClientAssertionSigner,
        >() {
        }
    }
}

#[cfg(feature = "client")]
mod client_exports {
    #[test]
    fn exposes_cache_config_and_stream_origin() {
        let _cfg = turbomcp::client::CacheConfig::default();
        let _origin = turbomcp::client::InboundStreamOrigin::Unassociated;
    }
}

#[test]
fn exposes_elicitation_schema_builder_and_tool_name_validator() {
    let schema = turbomcp::prelude::ElicitationSchemaBuilder::new()
        .string("name")
        .required()
        .build();
    assert_eq!(schema["type"], "object");
    assert!(turbomcp::neutral::validate_tool_name("valid_tool").is_ok());
    assert!(turbomcp::neutral::validate_tool_name("").is_err());
}
