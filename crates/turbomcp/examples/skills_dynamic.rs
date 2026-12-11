//! Build an Agent Skills catalog in code, including a dynamic manifest.
//!
//! A dynamic skill still has a stable `SKILL.md` entry point, but tells hosts
//! that its supporting resources are generated and have no stable digests.
//!
//! ```text
//! cargo run -p turbomcp --example skills_dynamic --features ext-skills
//! ```

use std::sync::Arc;

use serde_json::json;
use turbomcp::prelude::*;
use turbomcp::skills::{Skill, SkillCatalog, SkillsExtension};

#[derive(Clone)]
struct Skills;

#[server(name = "skills-dynamic", version = "1.0.0")]
impl Skills {}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let uri = "skill://greeter/SKILL.md";
    let frontmatter = json!({
        "name": "greeter",
        "description": "Greet a user in a requested tone."
    })
    .as_object()
    .expect("object")
    .clone();
    let skill_md =
        b"---\nname: greeter\ndescription: Greet a user in a requested tone.\n---\n# Greeter\n";

    let catalog = SkillCatalog::builder()
        .skill(Skill::dynamic(uri, frontmatter))
        .file(uri, skill_md.to_vec())
        .file(
            "skill://greeter/examples/friendly.txt",
            b"Hi! It's great to hear from you.\n".to_vec(),
        )
        .build()?;

    Skills
        .into_server()
        .with_extension(Arc::new(SkillsExtension::new(catalog)))
        .serve(stdio())
        .await?;
    Ok(())
}
