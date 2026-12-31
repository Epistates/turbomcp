//! Wire types for `io.modelcontextprotocol/skills` (base revision
//! `2026-07-28`).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::catalog::digest_of;
use crate::frontmatter::FrontmatterError;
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

/// Why a retrieved file does not match a skill's manifest or frontmatter.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum VerifyError {
    /// The URI is not in the entry's complete manifest.
    #[error("{uri} is not in the skill's manifest")]
    NotInManifest {
        /// URI that was not present in the manifest.
        uri: String,
    },
    /// The entry is dynamic and carries no digests to verify against.
    #[error("the skill's manifest is dynamic; no digest can be verified")]
    DynamicManifest,
    /// The retrieved bytes differ in length.
    #[error("{uri} is {actual} bytes, but the manifest says {expected}")]
    Size {
        /// URI whose size differed.
        uri: String,
        /// Manifest-declared size.
        expected: u64,
        /// Retrieved size.
        actual: u64,
    },
    /// The retrieved bytes differ in digest.
    #[error("{uri} digest is {actual}, but the manifest says {expected}")]
    Digest {
        /// URI whose digest differed.
        uri: String,
        /// Manifest-declared digest.
        expected: String,
        /// Digest of the retrieved bytes.
        actual: String,
    },
    /// The `SKILL.md` frontmatter does not match the entry.
    #[error("SKILL.md frontmatter does not match the entry: {0}")]
    Frontmatter(#[from] FrontmatterError),
    /// The entry and the retrieved frontmatter are both valid but differ.
    #[error("SKILL.md frontmatter differs from the entry")]
    FrontmatterMismatch,
}

/// Why a wire [`Skill`] entry fails structural validation.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum SkillValidationError {
    /// The skill URI is malformed, unsafe, or does not end in `/SKILL.md`.
    #[error("invalid skill URI `{0}`")]
    InvalidUri(String),
    /// A required frontmatter string field is missing or blank.
    #[error("skill `{uri}` frontmatter requires a non-empty string `{field}`")]
    MissingField {
        /// Skill URI.
        uri: String,
        /// Missing or blank field name.
        field: &'static str,
    },
    /// The skill `name` violates Agent Skills naming rules (1–64 lowercase
    /// letters/digits with single internal hyphens).
    #[error("skill `{uri}` has invalid Agent Skills name `{name}`")]
    InvalidName {
        /// Skill URI.
        uri: String,
        /// Rejected name.
        name: String,
    },
    /// The skill URI's final directory segment does not match `frontmatter.name`.
    #[error("skill `{uri}` has frontmatter name `{name}`, but its URI names `{segment}`")]
    NameMismatch {
        /// Skill URI.
        uri: String,
        /// Frontmatter name.
        name: String,
        /// Percent-decoded parent URI segment.
        segment: String,
    },
    /// A manifest entry is invalid, duplicated, outside the skill, or missing `SKILL.md`.
    #[error("skill `{uri}` has an invalid manifest: {reason}")]
    InvalidManifest {
        /// Skill URI.
        uri: String,
        /// Why validation failed.
        reason: String,
    },
}

/// Validate an Agent Skills name: 1–64 Unicode scalar values consisting of
/// lowercase (or caseless) letters, ASCII digits, and single internal hyphens
/// (no leading, trailing, or consecutive hyphens).
#[must_use]
pub fn is_valid_skill_name(name: &str) -> bool {
    let count = name.chars().count();
    if !(1..=64).contains(&count) {
        return false;
    }
    if name.starts_with('-') || name.ends_with('-') || name.contains("--") {
        return false;
    }
    name.chars().all(|c| {
        c == '-'
            || c.is_ascii_digit()
            || (c.is_alphabetic() && c.to_lowercase().eq(std::iter::once(c)))
    })
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// RFC 3986 percent-encode one path segment, keeping unreserved characters
/// (`ALPHA / DIGIT / "-" / "." / "_" / "~"`) unencoded.
pub(crate) fn percent_encode_segment(segment: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(segment.len());
    for &b in segment.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Percent-decode one URI path segment into raw bytes, returning `None` on
/// malformed `%` escape sequences.
pub(crate) fn percent_decode_segment_bytes(segment: &str) -> Option<Vec<u8>> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = hex_nibble(*bytes.get(i + 1)?)?;
            let lo = hex_nibble(*bytes.get(i + 2)?)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(out)
}

/// Percent-decode one URI path segment as UTF-8.
pub(crate) fn percent_decode_segment(segment: &str) -> Option<String> {
    let bytes = percent_decode_segment_bytes(segment)?;
    String::from_utf8(bytes).ok()
}

/// Reject control/whitespace characters, malformed percent-escapes, encoded
/// path separators or NUL bytes, and raw or percent-encoded dot segments
/// (`.` / `..`).
pub(crate) fn is_safe_uri(uri: &str) -> bool {
    if uri.is_empty() || uri.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let path = uri.split(['?', '#']).next().unwrap_or(uri);
    let rest = path
        .split_once("://")
        .map_or(path, |(_, remainder)| remainder);
    if rest.is_empty() {
        return false;
    }
    for segment in rest.split('/') {
        let Some(decoded) = percent_decode_segment_bytes(segment) else {
            return false;
        };
        if decoded == b"."
            || decoded == b".."
            || decoded
                .iter()
                .any(|&b| b == 0 || b == b'/' || b == b'\\' || b < 0x20 || b == 0x7f)
        {
            return false;
        }
    }
    true
}

fn is_valid_sha256_digest(digest: &str) -> bool {
    let Some(hex) = digest.strip_prefix("sha256:") else {
        return false;
    };
    hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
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

impl SkillResource {
    /// Verify `bytes` against this manifest entry's declared size and SHA-256
    /// digest.
    ///
    /// # Errors
    /// Returns [`VerifyError::Size`] or [`VerifyError::Digest`] on mismatch.
    pub fn verify(&self, bytes: &[u8]) -> Result<(), VerifyError> {
        let actual_size = bytes.len() as u64;
        if self.size != actual_size {
            return Err(VerifyError::Size {
                uri: self.uri.clone(),
                expected: self.size,
                actual: actual_size,
            });
        }
        let actual_digest = digest_of(bytes);
        if self.digest != actual_digest {
            return Err(VerifyError::Digest {
                uri: self.uri.clone(),
                expected: self.digest.clone(),
                actual: actual_digest,
            });
        }
        Ok(())
    }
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

    /// Validate this skill entry's URI, required frontmatter fields, Agent
    /// Skills naming rules, URI-to-name match, and manifest integrity.
    ///
    /// # Errors
    /// Returns [`SkillValidationError`] on the first invariant violation.
    pub fn validate(&self) -> Result<(), SkillValidationError> {
        let Some(root) = self.uri.strip_suffix("/SKILL.md") else {
            return Err(SkillValidationError::InvalidUri(self.uri.clone()));
        };
        if !is_safe_uri(&self.uri) {
            return Err(SkillValidationError::InvalidUri(self.uri.clone()));
        }
        let name = self
            .name()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| SkillValidationError::MissingField {
                uri: self.uri.clone(),
                field: "name",
            })?;
        if self
            .description()
            .filter(|s| !s.trim().is_empty())
            .is_none()
        {
            return Err(SkillValidationError::MissingField {
                uri: self.uri.clone(),
                field: "description",
            });
        }
        if !is_valid_skill_name(name) {
            return Err(SkillValidationError::InvalidName {
                uri: self.uri.clone(),
                name: name.to_owned(),
            });
        }
        let raw_segment = root.rsplit('/').next().unwrap_or(root);
        let segment = percent_decode_segment(raw_segment)
            .ok_or_else(|| SkillValidationError::InvalidUri(self.uri.clone()))?;
        if name != segment {
            return Err(SkillValidationError::NameMismatch {
                uri: self.uri.clone(),
                name: name.to_owned(),
                segment,
            });
        }
        if let SkillResources::Manifest(resources) = &self.resources {
            let prefix = &self.uri[..self.uri.len() - "SKILL.md".len()];
            let mut seen = BTreeSet::new();
            let mut has_skill_md = false;
            for resource in resources {
                if !is_safe_uri(&resource.uri) {
                    return Err(SkillValidationError::InvalidManifest {
                        uri: self.uri.clone(),
                        reason: format!("unsafe manifest resource URI `{}`", resource.uri),
                    });
                }
                if !resource.uri.starts_with(prefix) {
                    return Err(SkillValidationError::InvalidManifest {
                        uri: self.uri.clone(),
                        reason: format!("resource `{}` is outside skill prefix", resource.uri),
                    });
                }
                if !seen.insert(resource.uri.as_str()) {
                    return Err(SkillValidationError::InvalidManifest {
                        uri: self.uri.clone(),
                        reason: format!("duplicate manifest entry `{}`", resource.uri),
                    });
                }
                if !is_valid_sha256_digest(&resource.digest) {
                    return Err(SkillValidationError::InvalidManifest {
                        uri: self.uri.clone(),
                        reason: format!(
                            "resource `{}` has malformed sha256 digest `{}`",
                            resource.uri, resource.digest
                        ),
                    });
                }
                if resource.uri == self.uri {
                    has_skill_md = true;
                }
            }
            if !has_skill_md {
                return Err(SkillValidationError::InvalidManifest {
                    uri: self.uri.clone(),
                    reason: "manifest must include the skill's SKILL.md entry".to_owned(),
                });
            }
        }
        Ok(())
    }
}

/// `skills/list` result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListSkillsResult {
    /// `"complete"` on `2026-07-28+`, omitted on `2025-11-25`.
    #[serde(
        rename = "resultType",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub result_type: Option<String>,
    /// One page of atomic skill entries.
    pub skills: Vec<Skill>,
    /// Opaque cursor for the next page.
    #[serde(
        rename = "nextCursor",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub next_cursor: Option<String>,
    /// Freshness hint in milliseconds (`2026-07-28+`).
    #[serde(rename = "ttlMs", default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
    /// Shared-cache scope (`2026-07-28+`).
    #[serde(
        rename = "cacheScope",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub cache_scope: Option<CacheScope>,
}

/// `skills/get` result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GetSkillResult {
    /// `"complete"` on `2026-07-28+`, omitted on `2025-11-25`.
    #[serde(
        rename = "resultType",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub result_type: Option<String>,
    /// The requested entry.
    pub skill: Skill,
    /// Freshness hint in milliseconds (`2026-07-28+`).
    #[serde(rename = "ttlMs", default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
    /// Shared-cache scope (`2026-07-28+`).
    #[serde(
        rename = "cacheScope",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub cache_scope: Option<CacheScope>,
}

/// `resources/directory/read` result.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadResourceDirectoryResult {
    /// `"complete"` on `2026-07-28+`, omitted on `2025-11-25`.
    #[serde(
        rename = "resultType",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub result_type: Option<String>,
    /// Direct children of the directory.
    pub resources: Vec<Resource>,
    /// Opaque cursor for the next page.
    #[serde(
        rename = "nextCursor",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub next_cursor: Option<String>,
    /// Freshness hint in milliseconds (`2026-07-28+`).
    #[serde(rename = "ttlMs", default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
    /// Shared-cache scope (`2026-07-28+`).
    #[serde(
        rename = "cacheScope",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub cache_scope: Option<CacheScope>,
}

/// The constant `resultType` value on every result in this extension.
pub const RESULT_TYPE_COMPLETE: &str = "complete";

#[cfg(test)]
mod tests {
    use super::percent_encode_segment;

    #[test]
    fn percent_encode_segment_encodes_reserved_and_utf8_bytes() {
        assert_eq!(
            percent_encode_segment("100% done?.md"),
            "100%25%20done%3F.md"
        );
        assert_eq!(percent_encode_segment("a#b c"), "a%23b%20c");
        assert_eq!(percent_encode_segment("a-zA-Z0-9._~"), "a-zA-Z0-9._~");
        assert_eq!(percent_encode_segment("caf\u{00e9}"), "caf%C3%A9");
    }
}
