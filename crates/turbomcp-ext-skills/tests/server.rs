#![cfg(feature = "server")]

use serde_json::{Value, json};
use turbomcp_core::{JsonRpcMessage, JsonRpcRequest, RequestContext};
use turbomcp_ext_skills::{
    CacheScope, EXTENSION_ID, RESOURCES_DIRECTORY_READ, SKILLS_GET, SKILLS_LIST, Skill,
    SkillCatalog, SkillsExtension,
};
use turbomcp_server::{Extension, ExtensionRequest};

fn catalog() -> SkillCatalog {
    let frontmatter = json!({
        "name": "refunds",
        "description": "Process refunds",
        "license": "Apache-2.0"
    })
    .as_object()
    .unwrap()
    .clone();
    SkillCatalog::builder()
        .skill(Skill::new("skill://refunds/SKILL.md", frontmatter.clone()))
        .file(
            "skill://refunds/SKILL.md",
            b"---\nname: refunds\ndescription: Process refunds\nlicense: Apache-2.0\n---\n"
                .to_vec(),
        )
        .file("skill://refunds/examples/email.md", b"hello".to_vec())
        .build()
        .unwrap()
}

fn request(id: i64, method: &str, params: Value) -> ExtensionRequest {
    ExtensionRequest::new(
        JsonRpcRequest::new(id, method, Some(params)),
        RequestContext::default(),
    )
}

fn result(message: JsonRpcMessage) -> Value {
    match message {
        JsonRpcMessage::Response(response) => {
            assert!(response.error.is_none(), "unexpected error: {response:?}");
            response.result.unwrap()
        }
        other => panic!("expected response, got {other:?}"),
    }
}

fn error_code(message: JsonRpcMessage) -> i32 {
    match message {
        JsonRpcMessage::Response(response) => response.error.expect("error").code,
        other => panic!("expected response, got {other:?}"),
    }
}

#[tokio::test]
async fn lists_and_gets_skills_with_cache_envelopes() {
    let extension = SkillsExtension::new(catalog()).with_cache(60_000, CacheScope::Private);
    let listed = result(extension.dispatch(request(1, SKILLS_LIST, json!({}))).await);
    assert_eq!(listed["resultType"], "complete");
    assert_eq!(listed["ttlMs"], 60_000);
    assert_eq!(listed["cacheScope"], "private");
    assert_eq!(listed["skills"][0]["uri"], "skill://refunds/SKILL.md");
    assert_eq!(listed["skills"][0]["frontmatter"]["license"], "Apache-2.0");

    let got = result(
        extension
            .dispatch(request(
                2,
                SKILLS_GET,
                json!({ "uri": "skill://refunds/SKILL.md" }),
            ))
            .await,
    );
    assert_eq!(got["skill"], listed["skills"][0]);
}

#[tokio::test]
async fn pagination_never_splits_an_entry() {
    let frontmatter = |name: &str, description: &str| {
        json!({ "name": name, "description": description })
            .as_object()
            .unwrap()
            .clone()
    };
    let catalog = SkillCatalog::builder()
        .skill(Skill::new(
            "skill://refunds/SKILL.md",
            frontmatter("refunds", "Process refunds"),
        ))
        .file(
            "skill://refunds/SKILL.md",
            b"---\nname: refunds\ndescription: Process refunds\n---\n".to_vec(),
        )
        .skill(Skill::new(
            "skill://reports/SKILL.md",
            frontmatter("reports", "Build reports"),
        ))
        .file(
            "skill://reports/SKILL.md",
            b"---\nname: reports\ndescription: Build reports\n---\n".to_vec(),
        )
        .build()
        .unwrap();
    let extension = SkillsExtension::new(catalog).with_page_size(1);
    let first = result(extension.dispatch(request(1, SKILLS_LIST, json!({}))).await);
    assert_eq!(first["skills"].as_array().unwrap().len(), 1);
    let cursor = first["nextCursor"].as_str().unwrap();
    let second = result(
        extension
            .dispatch(request(2, SKILLS_LIST, json!({ "cursor": cursor })))
            .await,
    );
    assert_eq!(second["skills"].as_array().unwrap().len(), 1);
    assert_eq!(second["skills"][0]["uri"], "skill://reports/SKILL.md");
    assert!(second.get("nextCursor").is_none());
}

#[tokio::test]
async fn unknown_skills_and_bad_cursors_are_invalid_params() {
    let extension = SkillsExtension::new(catalog());
    assert_eq!(
        error_code(
            extension
                .dispatch(request(
                    1,
                    SKILLS_GET,
                    json!({ "uri": "skill://missing/SKILL.md" })
                ))
                .await
        ),
        -32602
    );
    assert_eq!(
        error_code(
            extension
                .dispatch(request(2, SKILLS_LIST, json!({ "cursor": "nonsense" })))
                .await
        ),
        -32602
    );
}

#[tokio::test]
async fn directory_reads_are_capability_gated() {
    let mut extension = SkillsExtension::new(catalog());
    assert!(!extension.methods().contains(&RESOURCES_DIRECTORY_READ));
    assert_eq!(extension.settings(), json!({}));

    extension = extension.with_directory_read(true);
    assert!(extension.methods().contains(&RESOURCES_DIRECTORY_READ));
    assert_eq!(extension.settings(), json!({ "directoryRead": true }));
    let read = result(
        extension
            .dispatch(request(
                3,
                RESOURCES_DIRECTORY_READ,
                json!({ "uri": "skill://refunds" }),
            ))
            .await,
    );
    assert_eq!(read["resultType"], "complete");
    assert_eq!(read["resources"][0]["uri"], "skill://refunds/SKILL.md");
    assert_eq!(read["resources"][1]["uri"], "skill://refunds/examples");
    assert_eq!(read["resources"][1]["mimeType"], "inode/directory");
}

#[tokio::test]
async fn resource_reads_cover_files_but_not_unrelated_schemes() {
    let extension = SkillsExtension::new(catalog());
    let context = RequestContext::default();
    let text = extension
        .read_resource("skill://refunds/SKILL.md", &context)
        .await
        .expect("claimed")
        .expect("served");
    assert!(matches!(
        &text.contents[0],
        turbomcp_protocol::neutral::ResourceContents::Text { text, .. } if text.contains("# ")
            || text.contains("name: refunds")
    ));
    let binary = extension
        .read_resource("skill://refunds/examples/email.md", &context)
        .await
        .expect("claimed")
        .expect("served");
    assert!(matches!(
        &binary.contents[0],
        turbomcp_protocol::neutral::ResourceContents::Text { .. }
    ));
    assert!(
        extension
            .read_resource("file:///etc/passwd", &context)
            .await
            .is_none()
    );
    assert!(
        extension
            .read_resource("skill://refunds/missing.md", &context)
            .await
            .expect("claimed")
            .is_err()
    );
    assert_eq!(extension.id(), EXTENSION_ID);
    assert!(extension.contributes_resources());
}

#[tokio::test]
async fn uppercase_skill_scheme_is_claimed() {
    let extension = SkillsExtension::new(catalog());
    let context = RequestContext::default();
    let err = extension
        .read_resource("SKILL://refunds/missing.md", &context)
        .await
        .expect("claimed")
        .unwrap_err();
    assert_eq!(
        err.jsonrpc_code(&turbomcp_core::ProtocolVersion::V2025_11_25),
        turbomcp_core::codes::LEGACY_RESOURCE_NOT_FOUND
    );
    assert_eq!(
        err.jsonrpc_code(&turbomcp_core::ProtocolVersion::V2026_07_28),
        turbomcp_core::codes::INVALID_PARAMS
    );
}

#[tokio::test]
async fn version_negotiation_omits_cache_envelope_on_2025_11_25() {
    use turbomcp_core::ProtocolVersion;

    let extension = SkillsExtension::new(catalog())
        .with_directory_read(true)
        .with_cache(60_000, CacheScope::Private);
    assert!(!extension.requires_client_declaration());
    assert_eq!(
        extension.protocol_versions(),
        &[ProtocolVersion::V2025_11_25, ProtocolVersion::V2026_07_28]
    );

    let legacy_req = |method: &str, params: Value| {
        ExtensionRequest::new(
            JsonRpcRequest::new(1, method, Some(params)),
            RequestContext::new(ProtocolVersion::V2025_11_25),
        )
    };
    let listed = result(extension.dispatch(legacy_req(SKILLS_LIST, json!({}))).await);
    assert!(listed.get("resultType").is_none());
    assert!(listed.get("ttlMs").is_none());
    assert!(listed.get("cacheScope").is_none());
    assert_eq!(listed["skills"].as_array().unwrap().len(), 1);

    let got = result(
        extension
            .dispatch(legacy_req(
                SKILLS_GET,
                json!({ "uri": "skill://refunds/SKILL.md" }),
            ))
            .await,
    );
    assert!(got.get("resultType").is_none());
    assert!(got.get("ttlMs").is_none());
    assert!(got.get("cacheScope").is_none());

    let dir = result(
        extension
            .dispatch(legacy_req(
                RESOURCES_DIRECTORY_READ,
                json!({ "uri": "skill://refunds" }),
            ))
            .await,
    );
    assert!(dir.get("resultType").is_none());
    assert!(dir.get("ttlMs").is_none());
    assert!(dir.get("cacheScope").is_none());
}

#[tokio::test]
async fn nul_byte_text_files_are_served_as_blobs() {
    let frontmatter = json!({
        "name": "refunds",
        "description": "Process refunds"
    })
    .as_object()
    .unwrap()
    .clone();
    let catalog = SkillCatalog::builder()
        .skill(Skill::new("skill://refunds/SKILL.md", frontmatter))
        .file(
            "skill://refunds/SKILL.md",
            b"---\nname: refunds\ndescription: Process refunds\n---\n".to_vec(),
        )
        .file("skill://refunds/nul.txt", b"hello\0world".to_vec())
        .build()
        .unwrap();
    let extension = SkillsExtension::new(catalog);
    let read = extension
        .read_resource("skill://refunds/nul.txt", &RequestContext::default())
        .await
        .expect("claimed")
        .expect("served");
    assert!(matches!(
        &read.contents[0],
        turbomcp_protocol::neutral::ResourceContents::Blob { mime_type, .. }
            if mime_type.as_deref() == Some("text/plain")
    ));
}

#[tokio::test]
async fn dispatcher_serves_skills_to_non_declaring_clients() {
    use std::sync::Arc;
    use turbomcp_core::Implementation;
    use turbomcp_server::{McpServerCore, MethodRouter, ServerConfig, VersionDispatcher};

    #[derive(Clone)]
    struct Empty;
    impl McpServerCore for Empty {
        fn server_info(&self) -> Implementation {
            Implementation::new("empty", "1.0.0")
        }
    }

    let ext = SkillsExtension::new(catalog()).with_directory_read(true);
    let dispatcher = VersionDispatcher::with_config(
        Empty,
        MethodRouter::new(),
        ServerConfig::new().with_extension(Arc::new(ext)),
    );

    // Client does NOT declare `io.modelcontextprotocol/skills` in capabilities.
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
    });

    let listed = dispatcher
        .dispatch_one(JsonRpcRequest::new(
            1,
            SKILLS_LIST,
            Some(json!({ "_meta": meta })),
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        result(listed)["skills"][0]["uri"],
        "skill://refunds/SKILL.md"
    );

    let read = dispatcher
        .dispatch_one(JsonRpcRequest::new(
            2,
            "resources/read",
            Some(json!({ "uri": "skill://refunds/examples/email.md", "_meta": meta })),
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result(read)["contents"][0]["text"], "hello");
}
