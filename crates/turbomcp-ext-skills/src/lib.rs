//! TurboMCP v4 Skills extension — `io.modelcontextprotocol/skills`.
//!
//! Servers publish Agent Skills as ordinary resources. The extension adds
//! `skills/list`, `skills/get`, and (optionally) `resources/directory/read`;
//! file bytes always flow through the base `resources/read` method. Each
//! entry carries frontmatter and either a complete digest manifest for file
//! verification or an explicit `dynamic` marker.
//!
//! ```no_run
//! # #[cfg(feature = "server")]
//! # use turbomcp_server::{IntoServerBuilder, McpServerCore};
//! # #[cfg(feature = "server")]
//! # fn install(my_server: impl McpServerCore) -> Result<(), Box<dyn std::error::Error>> {
//! use turbomcp_ext_skills::{SkillCatalog, SkillsExtension};
//!
//! let catalog = SkillCatalog::from_dir("./skills")?;
//! let extension = SkillsExtension::new(catalog).with_directory_read(true);
//! let dispatcher = my_server
//!     .into_server()
//!     .with_extension(std::sync::Arc::new(extension))
//!     .build();
//! # Ok(())
//! # }
//! ```
//!
//! The `client` feature adds typed discovery and verification helpers. Skill
//! activation, approval, and model-context insertion are host decisions.

#![cfg_attr(docsrs, feature(doc_cfg))]
#![deny(unsafe_code)]
#![warn(missing_docs)]

pub mod catalog;
pub mod wire;

#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub mod client;
#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub mod server;

mod frontmatter;
mod safe_fs;

pub use catalog::{
    CatalogError, CatalogFile, DirectoryEntry, DirectoryOptions, DirectoryPolicy, SkillCatalog,
    SkillCatalogBuilder, SkillLimits, digest_of,
};
pub use frontmatter::FrontmatterError;
pub use wire::{
    CacheScope, DIRECTORY_MIME_TYPE, EXTENSION_ID, RESOURCES_DIRECTORY_READ, SKILL_MIME_TYPE,
    SKILLS_GET, SKILLS_LIST, Skill, SkillResource, SkillResources, SkillValidationError,
    VerifyError, is_valid_skill_name,
};

#[cfg(feature = "client")]
pub use client::{
    SkillRef, declare, get_skill, list_skills, read_skill_directory, read_skill_file,
    server_supports_directory_read, server_supports_skills, verify_file, verify_frontmatter,
};
#[cfg(feature = "server")]
pub use server::SkillsExtension;

impl Skill {
    /// Build an entry from a `SKILL.md`'s bytes. The manifest starts empty;
    /// [`SkillCatalogBuilder`] fills it from the
    /// files registered under the skill's URI.
    ///
    /// # Errors
    /// Returns [`FrontmatterError`] when `bytes` has no valid Skills
    /// frontmatter.
    pub fn from_skill_md(uri: impl Into<String>, bytes: &[u8]) -> Result<Self, FrontmatterError> {
        let frontmatter = frontmatter::parse(bytes)?;
        Ok(Self::new(uri, frontmatter))
    }
}
