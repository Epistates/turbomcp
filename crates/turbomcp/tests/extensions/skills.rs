//! Skills end-to-end through the real client: discovery advertises the
//! extension and the core `resources` capability, and skill files read through
//! `resources/read` even though the server registers no annotated resource.

use std::sync::Arc;

use serde_json::json;
use turbomcp::client::{Client, ClientBuilder, ConnectMode};
use turbomcp::prelude::*;
use turbomcp::skills::{self, EXTENSION_ID, Skill, SkillCatalog, SkillsExtension};

#[derive(Clone)]
struct Empty;

impl McpServerCore for Empty {
    fn server_info(&self) -> Implementation {
        Implementation::new("empty", "1.0.0")
    }
}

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
        .skill(Skill::new("skill://refunds/SKILL.md", frontmatter))
        .file(
            "skill://refunds/SKILL.md",
            b"---\nname: refunds\ndescription: Process refunds\nlicense: Apache-2.0\n---\n# Refunds\n"
                .to_vec(),
        )
        .file(
            "skill://refunds/examples/email.md",
            b"Subject: refund\n".to_vec(),
        )
        .build()
        .unwrap()
}

async fn connect() -> Client {
    let extension = SkillsExtension::new(catalog()).with_directory_read(true);
    turbomcp::testing::connect(
        Empty.into_server().with_extension(Arc::new(extension)),
        skills::declare(
            ClientBuilder::new("skills-client", "1.0.0").with_connect_mode(ConnectMode::Stateless),
            true,
        ),
    )
    .await
    .expect("handshake")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discover_advertises_skills_and_resources() {
    let client = connect().await;
    let caps = client.server_capabilities();
    assert!(caps.extensions.contains_key(EXTENSION_ID), "{caps:?}");
    assert!(caps.resources.is_some(), "{caps:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_and_reads_work_without_core_resources() {
    let client = connect().await;

    let listed = skills::list_skills(&client, None)
        .await
        .expect("skills/list");
    assert_eq!(listed.skills.len(), 1);
    assert_eq!(listed.skills[0].name(), Some("refunds"));
    assert_eq!(listed.skills[0].description(), Some("Process refunds"));

    let got = skills::get_skill(&client, "skill://refunds/SKILL.md")
        .await
        .expect("skills/get");
    assert_eq!(got.skill, listed.skills[0]);

    let read = skills::read_skill_file(&client, "skill://refunds/examples/email.md")
        .await
        .expect("resources/read");
    assert!(matches!(
        &read.contents[0],
        turbomcp::neutral::ResourceContents::Text { text, .. } if text == "Subject: refund\n"
    ));

    let directory = skills::read_skill_directory(&client, "skill://refunds", None)
        .await
        .expect("resources/directory/read");
    assert_eq!(directory.resources.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resources_list_is_empty_but_available() {
    let client = connect().await;
    let resources = client.list_resources().await.expect("resources/list");
    assert!(resources.resources.is_empty());
}
