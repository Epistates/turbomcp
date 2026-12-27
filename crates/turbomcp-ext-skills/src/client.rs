//! Client helpers for `io.modelcontextprotocol/skills`.
//!
//! Activation, user approval, `allowed-tools`, cross-server reads, nested
//! skills, and model-context insertion remain host decisions. These helpers
//! make the safe path — declare, discover, verify, then read — explicit.

use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use thiserror::Error;
use turbomcp_client::{Client, ClientBuilder, ClientError, ClientResult};
use turbomcp_protocol::neutral;

use crate::catalog::digest_of;
use crate::frontmatter::{self, FrontmatterError};
use crate::wire::{
    EXTENSION_ID, GetSkillResult, ListSkillsResult, RESOURCES_DIRECTORY_READ,
    ReadResourceDirectoryResult, SKILLS_GET, SKILLS_LIST, Skill, SkillResources,
};

/// A skill's identity: the server that served it plus its URI. Names are
/// labels, not globally unique identifiers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillRef {
    /// The server's `serverInfo.name`, when the handshake supplied one.
    pub server: Option<String>,
    /// The skill's `SKILL.md` URI.
    pub uri: String,
}

impl SkillRef {
    /// Identify `uri` on `client`'s server.
    #[must_use]
    pub fn new(client: &Client, uri: impl Into<String>) -> Self {
        Self {
            server: client.server_info().map(|info| info.name.clone()),
            uri: uri.into(),
        }
    }
}

/// Why a retrieved file does not match the entry the host retained.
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

/// Add the Skills extension declaration to a client builder.
#[must_use]
pub fn declare(builder: ClientBuilder, directory_read: bool) -> ClientBuilder {
    let settings = if directory_read {
        json!({ "directoryRead": true })
    } else {
        json!({})
    };
    builder.with_extension(EXTENSION_ID, settings)
}

/// One page of `skills/list`.
///
/// # Errors
/// Propagates request failures and returns [`ClientError::Protocol`] when the
/// result does not match the Skills wire type.
pub async fn list_skills(client: &Client, cursor: Option<&str>) -> ClientResult<ListSkillsResult> {
    let mut params = Map::new();
    if let Some(cursor) = cursor {
        params.insert("cursor".to_owned(), Value::String(cursor.to_owned()));
    }
    request(client, SKILLS_LIST, params).await
}

/// `skills/get` for `uri`.
///
/// # Errors
/// Propagates request failures and returns [`ClientError::Protocol`] when the
/// result does not match the Skills wire type.
pub async fn get_skill(client: &Client, uri: &str) -> ClientResult<GetSkillResult> {
    let mut params = Map::new();
    params.insert("uri".to_owned(), Value::String(uri.to_owned()));
    request(client, SKILLS_GET, params).await
}

/// Read a skill file through ordinary `resources/read`.
///
/// # Errors
/// Propagates the resource-read failure.
pub async fn read_skill_file(
    client: &Client,
    uri: &str,
) -> ClientResult<neutral::ReadResourceResult> {
    client.read_resource(uri.to_owned()).await
}

/// One page of `resources/directory/read`.
///
/// # Errors
/// Propagates request failures and returns [`ClientError::Protocol`] when the
/// result does not match the Skills wire type.
pub async fn read_skill_directory(
    client: &Client,
    uri: &str,
    cursor: Option<&str>,
) -> ClientResult<ReadResourceDirectoryResult> {
    let mut params = Map::new();
    params.insert("uri".to_owned(), Value::String(uri.to_owned()));
    if let Some(cursor) = cursor {
        params.insert("cursor".to_owned(), Value::String(cursor.to_owned()));
    }
    request(client, RESOURCES_DIRECTORY_READ, params).await
}

/// Verify raw bytes against the entry the host retained. `uri` must be a
/// member of the entry's complete manifest.
///
/// # Errors
/// Returns [`VerifyError::DynamicManifest`] for a dynamic entry,
/// [`VerifyError::NotInManifest`] for an unknown URI, or a size/digest mismatch.
pub fn verify_file(skill: &Skill, uri: &str, bytes: &[u8]) -> Result<(), VerifyError> {
    let resources = match &skill.resources {
        SkillResources::Manifest(resources) => resources,
        SkillResources::Dynamic => return Err(VerifyError::DynamicManifest),
    };
    let mut matches = resources.iter().filter(|resource| resource.uri == uri);
    let expected = matches.next().ok_or_else(|| VerifyError::NotInManifest {
        uri: uri.to_owned(),
    })?;
    if matches.next().is_some() {
        return Err(VerifyError::Digest {
            uri: uri.to_owned(),
            expected: expected.digest.clone(),
            actual: "duplicate manifest entry".to_owned(),
        });
    }
    if expected.size != bytes.len() as u64 {
        return Err(VerifyError::Size {
            uri: uri.to_owned(),
            expected: expected.size,
            actual: bytes.len() as u64,
        });
    }
    let actual = digest_of(bytes);
    if expected.digest != actual {
        return Err(VerifyError::Digest {
            uri: uri.to_owned(),
            expected: expected.digest.clone(),
            actual,
        });
    }
    Ok(())
}

/// Verify a `SKILL.md` body's frontmatter against the entry.
///
/// # Errors
/// Returns a frontmatter parse error or [`VerifyError::FrontmatterMismatch`]
/// when the parsed frontmatter differs from the catalog entry.
pub fn verify_frontmatter(skill: &Skill, skill_md: &[u8]) -> Result<(), VerifyError> {
    let frontmatter = frontmatter::parse(skill_md)?;
    if frontmatter != skill.frontmatter {
        return Err(VerifyError::FrontmatterMismatch);
    }
    Ok(())
}

async fn request<T: DeserializeOwned>(
    client: &Client,
    method: &str,
    params: Map<String, Value>,
) -> ClientResult<T> {
    let value = client.request(method, params).await?;
    serde_json::from_value(value)
        .map_err(|e| ClientError::Protocol(format!("{method} returned a malformed result: {e}")))
}
