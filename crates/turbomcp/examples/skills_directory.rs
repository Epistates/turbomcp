//! Serve an Agent Skills directory (`io.modelcontextprotocol/skills`).
//!
//! `SkillCatalog::from_dir` indexes `SKILL.md` frontmatter and every supporting
//! file. The extension contributes the core `resources` capability,
//! `skills/list`, `skills/get`, and optional `resources/directory/read`.
//!
//! ```text
//! cargo run -p turbomcp --example skills_directory --features ext-skills
//! ```

use std::sync::Arc;

use turbomcp::prelude::*;
use turbomcp::skills::{SkillCatalog, SkillsExtension};

#[derive(Clone)]
struct Skills;

#[server(name = "skills-directory", version = "1.0.0")]
impl Skills {}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/skills");
    let catalog = SkillCatalog::from_dir(root)?;

    Skills
        .into_server()
        .with_extension(Arc::new(
            SkillsExtension::new(catalog).with_directory_read(true),
        ))
        .serve(stdio())
        .await?;
    Ok(())
}
