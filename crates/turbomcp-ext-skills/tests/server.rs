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
    assert!(
        extension
            .read_resource("SKILL://refunds/missing.md", &context)
            .await
            .expect("claimed")
            .is_err()
    );
}
