//! Wire types for `io.modelcontextprotocol/skills` (base revision
//! `2026-07-28`).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use turbomcp_protocol::v2026_07_28::types::Resource;

/// The stable extension identifier.
pub const EXTENSION_ID: &str = "io.modelcontextprotocol/skills";
/// List the skills a server serves.
pub const SKILLS_LIST: &str = "skills/list";
/// Return one skill by the URI of its `SKILL.md`.
pub const SKILLS_GET: &str = "skills/get";
/// List the direct children of a directory resource.
pub const RESOURCES_DIRECTORY_READ: &str = "resources/directory/read";
/// The MIME type of a directory resource.
pub const DIRECTORY_MIME_TYPE: &str = "inode/directory";
/// The MIME type of a skill's required entry point.
pub const SKILL_MIME_TYPE: &str = "text/markdown";

/// `cacheScope` on a cacheable extension result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheScope {
    /// Only the requesting client may cache the response.
    #[default]
    Private,
    /// Shared intermediaries may cache the response.
    Public,
}

/// One file in a skill's manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillResource {
    /// The file's resource URI.
    pub uri: String,
    /// `sha256:<64 lowercase hex>` over the file's raw bytes.
    pub digest: String,
    /// Length of the file's raw bytes.
    pub size: u64,
}

/// A skill's file manifest, or the spec's `"dynamic"` marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkillResources {
    /// A complete, atomic manifest.
    Manifest(Vec<SkillResource>),
    /// Content is generated such that stable digests cannot be published.
    Dynamic,
}

impl Serialize for SkillResources {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Manifest(resources) => resources.serialize(serializer),
            Self::Dynamic => serializer.serialize_str("dynamic"),
        }
    }
}

impl<'de> Deserialize<'de> for SkillResources {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Manifest(Vec<SkillResource>),
            Dynamic(String),
        }
        match Repr::deserialize(deserializer)? {
            Repr::Manifest(resources) => Ok(Self::Manifest(resources)),
            Repr::Dynamic(marker) if marker == "dynamic" => Ok(Self::Dynamic),
            Repr::Dynamic(other) => Err(serde::de::Error::custom(format!(
                "skill resources must be a manifest or \"dynamic\", got {other:?}"
            ))),
        }
    }
}

/// A skill entry, as returned by `skills/list` and `skills/get`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Skill {
    /// URI of the skill's `SKILL.md`.
    pub uri: String,
    /// Verbatim YAML frontmatter, rendered as JSON. `name` and `description`
    /// are always present.
    pub frontmatter: Map<String, Value>,
    /// Complete file manifest, or `"dynamic"`.
    pub resources: SkillResources,
    /// Extension metadata.
    #[serde(rename = "_meta", default, skip_serializing_if = "Map::is_empty")]
    pub meta: Map<String, Value>,
}

impl Skill {
    /// An entry with an empty manifest.
    #[must_use]
    pub fn new(uri: impl Into<String>, frontmatter: Map<String, Value>) -> Self {
        Self {
            uri: uri.into(),
            frontmatter,
            resources: SkillResources::Manifest(Vec::new()),
            meta: Map::new(),
        }
    }

    /// An entry whose content is generated dynamically.
    #[must_use]
    pub fn dynamic(uri: impl Into<String>, frontmatter: Map<String, Value>) -> Self {
        Self {
            resources: SkillResources::Dynamic,
            ..Self::new(uri, frontmatter)
        }
    }

    /// Set the file manifest.
    #[must_use]
    pub fn with_resources(mut self, resources: Vec<SkillResource>) -> Self {
        self.resources = SkillResources::Manifest(resources);
        self
    }

    /// Add one `_meta` entry.
    #[must_use]
    pub fn with_meta_entry(mut self, key: impl Into<String>, value: Value) -> Self {
        self.meta.insert(key.into(), value);
        self
    }

    /// The required `name` frontmatter field.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.frontmatter.get("name").and_then(Value::as_str)
    }

    /// The required `description` frontmatter field.
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.frontmatter.get("description").and_then(Value::as_str)
    }
}

/// `skills/list` result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListSkillsResult {
    /// Always `"complete"`.
    #[serde(rename = "resultType")]
    pub result_type: String,
    /// One page of atomic skill entries.
    pub skills: Vec<Skill>,
    /// Opaque cursor for the next page.
    #[serde(rename = "nextCursor", skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Freshness hint in milliseconds.
    #[serde(rename = "ttlMs")]
    pub ttl_ms: u64,
    /// Shared-cache scope.
    #[serde(rename = "cacheScope")]
    pub cache_scope: CacheScope,
}

/// `skills/get` result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GetSkillResult {
    /// Always `"complete"`.
    #[serde(rename = "resultType")]
    pub result_type: String,
    /// The requested entry.
    pub skill: Skill,
    /// Freshness hint in milliseconds.
    #[serde(rename = "ttlMs")]
    pub ttl_ms: u64,
    /// Shared-cache scope.
    #[serde(rename = "cacheScope")]
    pub cache_scope: CacheScope,
}

/// `resources/directory/read` result.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadResourceDirectoryResult {
    /// Always `"complete"`.
    #[serde(rename = "resultType")]
    pub result_type: String,
    /// Direct children of the directory.
    pub resources: Vec<Resource>,
    /// Opaque cursor for the next page.
    #[serde(rename = "nextCursor", skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Freshness hint in milliseconds.
    #[serde(rename = "ttlMs")]
    pub ttl_ms: u64,
    /// Shared-cache scope.
    #[serde(rename = "cacheScope")]
    pub cache_scope: CacheScope,
}

/// The constant `resultType` value on every result in this extension.
pub const RESULT_TYPE_COMPLETE: &str = "complete";
