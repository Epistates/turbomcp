//! Client helpers for `io.modelcontextprotocol/skills`.
//!
//! Activation, user approval, `allowed-tools`, cross-server reads, nested
//! skills, and model-context insertion remain host decisions. These helpers
//! make the safe path — declare, discover, read, then verify — explicit.

use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use turbomcp_client::{Client, ClientBuilder, ClientError, ClientResult};
use turbomcp_protocol::neutral;

use crate::frontmatter;
pub use crate::wire::VerifyError;
use crate::wire::{
    EXTENSION_ID, GetSkillResult, ListSkillsResult, RESOURCES_DIRECTORY_READ,
    ReadResourceDirectoryResult, SKILLS_GET, SKILLS_LIST, Skill, SkillResources,
};

/// A skill's identity: a host-assigned server identifier plus its URI.
///
/// Per SEP-2640, hosts MUST identify servers by a host-assigned label, never
/// by the server's self-reported `serverInfo.name` (which an untrusted server
/// could spoof to collide with another server's cache or approval record).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SkillRef {
    /// Host-assigned server identifier (or, for deprecated
    /// [`SkillRef::new`], the server's `serverInfo.name`).
    pub server: Option<String>,
    /// The skill's `SKILL.md` URI.
    pub uri: String,
}

impl SkillRef {
    /// Identify `uri` on the server assigned `server_id` by the host.
    #[must_use]
    pub fn for_server(server_id: impl Into<String>, uri: impl Into<String>) -> Self {
        Self {
            server: Some(server_id.into()),
            uri: uri.into(),
        }
    }

    /// The server identifier associated with this skill reference, if any.
    #[must_use]
    pub fn server_id(&self) -> Option<&str> {
        self.server.as_deref()
    }

    /// Identify `uri` on `client`'s server using its self-reported
    /// `serverInfo.name`.
    #[deprecated(
        since = "4.1.0",
        note = "use `SkillRef::for_server(host_server_id, uri)` with a host-assigned server identifier instead of self-reported `serverInfo.name` (SEP-2640)"
    )]
    #[must_use]
    pub fn new(client: &Client, uri: impl Into<String>) -> Self {
        Self {
            server: client.server_info().map(|info| info.name.clone()),
            uri: uri.into(),
        }
    }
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

/// Whether the connected server advertised `io.modelcontextprotocol/skills`.
#[must_use]
pub fn server_supports_skills(client: &Client) -> bool {
    client
        .server_capabilities()
        .extensions
        .contains_key(EXTENSION_ID)
}

/// Whether the connected server advertised `io.modelcontextprotocol/skills`
/// with `directoryRead: true`.
#[must_use]
pub fn server_supports_directory_read(client: &Client) -> bool {
    client
        .server_capabilities()
        .extensions
        .get(EXTENSION_ID)
        .and_then(|settings| settings.get("directoryRead"))
        .and_then(Value::as_bool)
        == Some(true)
}

/// One page of `skills/list`.
///
/// # Errors
/// Returns [`ClientError::CapabilityMissing`] when the server did not declare
/// `io.modelcontextprotocol/skills`, propagates request failures, and returns
/// [`ClientError::Protocol`] when the result does not match the Skills wire
/// type.
pub async fn list_skills(client: &Client, cursor: Option<&str>) -> ClientResult<ListSkillsResult> {
    if !server_supports_skills(client) {
        return Err(ClientError::CapabilityMissing {
            capability: format!("extensions.{EXTENSION_ID}"),
            method: SKILLS_LIST.to_owned(),
        });
    }
    let mut params = Map::new();
    if let Some(cursor) = cursor {
        params.insert("cursor".to_owned(), Value::String(cursor.to_owned()));
    }
    request(client, SKILLS_LIST, params).await
}

/// `skills/get` for `uri`.
///
/// # Errors
/// Returns [`ClientError::CapabilityMissing`] when the server did not declare
/// `io.modelcontextprotocol/skills`, propagates request failures, and returns
/// [`ClientError::Protocol`] when the result does not match the Skills wire
/// type.
pub async fn get_skill(client: &Client, uri: &str) -> ClientResult<GetSkillResult> {
    if !server_supports_skills(client) {
        return Err(ClientError::CapabilityMissing {
            capability: format!("extensions.{EXTENSION_ID}"),
            method: SKILLS_GET.to_owned(),
        });
    }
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
/// Returns [`ClientError::CapabilityMissing`] when the server did not declare
/// `directoryRead: true` under `io.modelcontextprotocol/skills`, propagates
/// request failures, and returns [`ClientError::Protocol`] when the result
/// does not match the Skills wire type.
pub async fn read_skill_directory(
    client: &Client,
    uri: &str,
    cursor: Option<&str>,
) -> ClientResult<ReadResourceDirectoryResult> {
    if !server_supports_directory_read(client) {
        return Err(ClientError::CapabilityMissing {
            capability: format!("extensions.{EXTENSION_ID}.directoryRead"),
            method: RESOURCES_DIRECTORY_READ.to_owned(),
        });
    }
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
    expected.verify(bytes)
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
