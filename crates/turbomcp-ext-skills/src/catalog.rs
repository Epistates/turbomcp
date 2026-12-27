//! Skill catalogs: the bytes and metadata a [`SkillsExtension`](crate::SkillsExtension)
//! serves. Directory-backed and in-code catalogs share one resolver, so
//! `skills/get`, `resources/read`, and directory reads can never disagree.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::frontmatter::{self, FrontmatterError};
use crate::wire::{DIRECTORY_MIME_TYPE, SKILL_MIME_TYPE, Skill, SkillResource, SkillResources};

/// The most files a directory catalog will index.
pub const DEFAULT_MAX_FILES: usize = 10_000;
/// The deepest directory a catalog will descend.
pub const DEFAULT_MAX_DEPTH: usize = 64;
/// The most files one skill may carry, including `SKILL.md`.
pub const DEFAULT_MAX_FILES_PER_SKILL: usize = 512;
/// The most bytes one skill may carry, including `SKILL.md`.
pub const DEFAULT_MAX_BYTES_PER_SKILL: u64 = 16 * 1024 * 1024;

/// Per-skill bounds. The defaults follow the extension's recommended
/// 512-file / 16 MiB limits; [`unlimited`](Self::unlimited) is the explicit
/// escape hatch for catalogs that intentionally exceed them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkillLimits {
    /// Maximum files in one skill, including `SKILL.md`.
    pub max_files: usize,
    /// Maximum total raw bytes in one skill, including `SKILL.md`.
    pub max_bytes: u64,
}

impl Default for SkillLimits {
    fn default() -> Self {
        Self {
            max_files: DEFAULT_MAX_FILES_PER_SKILL,
            max_bytes: DEFAULT_MAX_BYTES_PER_SKILL,
        }
    }
}

impl SkillLimits {
    /// Explicit per-skill bounds.
    #[must_use]
    pub const fn new(max_files: usize, max_bytes: u64) -> Self {
        Self {
            max_files,
            max_bytes,
        }
    }

    /// No per-skill bound. The catalog still enforces its global file/depth
    /// bounds; this is an explicit override, not the default.
    #[must_use]
    pub const fn unlimited() -> Self {
        Self {
            max_files: usize::MAX,
            max_bytes: u64::MAX,
        }
    }
}

/// A file a catalog serves, with the exact bytes it will return.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogFile {
    /// Resource URI.
    pub uri: String,
    /// MIME type reported on reads and directory entries.
    pub mime_type: String,
    /// Raw bytes. Reads and digests use these same bytes.
    pub bytes: Vec<u8>,
}

impl CatalogFile {
    /// A file with an explicit MIME type.
    #[must_use]
    pub fn new(uri: impl Into<String>, mime_type: impl Into<String>, bytes: Vec<u8>) -> Self {
        Self {
            uri: uri.into(),
            mime_type: mime_type.into(),
            bytes,
        }
    }

    /// A file whose MIME type is inferred from its URI's extension.
    #[must_use]
    pub fn inferred(uri: impl Into<String>, bytes: Vec<u8>) -> Self {
        let uri = uri.into();
        let mime_type = mime_for_uri(&uri).to_owned();
        Self {
            uri,
            mime_type,
            bytes,
        }
    }

    /// SHA-256 digest in the extension's `sha256:<hex>` form.
    #[must_use]
    pub fn digest(&self) -> String {
        digest_of(&self.bytes)
    }
}

/// A direct child in a directory read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryEntry {
    /// Child URI.
    pub uri: String,
    /// Display name (the final URI segment).
    pub name: String,
    /// MIME type; `inode/directory` for subdirectories.
    pub mime_type: String,
    /// Byte size for files, when known.
    pub size: Option<u64>,
}

/// Why a catalog could not be built.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum CatalogError {
    /// A filesystem catalog could not be read.
    #[error("failed to read skill catalog: {0}")]
    Io(#[from] std::io::Error),
    /// A skill's `SKILL.md` frontmatter is invalid.
    #[error("{path}: {source}")]
    Frontmatter {
        /// Path to the invalid `SKILL.md`.
        path: PathBuf,
        /// The frontmatter parse failure.
        source: FrontmatterError,
    },
    /// The final URI path segment must equal `frontmatter.name`.
    #[error("skill `{uri}` has frontmatter name `{name}`, but its URI names `{segment}`")]
    NameMismatch {
        /// URI of the skill.
        uri: String,
        /// `frontmatter.name`.
        name: String,
        /// Final URI path segment.
        segment: String,
    },
    /// Two entries claim one URI.
    #[error("skill URI `{0}` is registered twice")]
    DuplicateSkill(String),
    /// A manifest names a file the catalog does not serve.
    #[error("skill `{skill}` manifest names `{uri}`, which the catalog does not serve")]
    MissingFile {
        /// Skill whose manifest is incomplete.
        skill: String,
        /// File URI absent from the catalog.
        uri: String,
    },
    /// A skill has no `SKILL.md` in the catalog.
    #[error("skill `{0}` has no SKILL.md file")]
    MissingSkillMd(String),
    /// A skill URI must identify its `SKILL.md`.
    #[error("skill URI `{0}` must end in `/SKILL.md`")]
    SkillUri(String),
    /// A skill entry must carry the required frontmatter field.
    #[error("skill `{uri}` frontmatter requires a string `{field}`")]
    FrontmatterField {
        /// URI of the skill.
        uri: String,
        /// Missing field.
        field: &'static str,
    },
    /// The entry's frontmatter differs from the `SKILL.md` bytes served.
    #[error("skill `{0}` frontmatter differs from its SKILL.md bytes")]
    FrontmatterMismatch(String),
    /// A manifest does not list exactly the files the catalog serves for it.
    #[error("skill `{skill}` manifest is not complete at `{uri}`: {reason}")]
    IncompleteManifest {
        /// Skill whose manifest is wrong.
        skill: String,
        /// File URI the problem concerns.
        uri: String,
        /// Why the manifest is wrong.
        reason: &'static str,
    },
    /// A skill exceeded a per-skill bound.
    #[error("skill `{skill}` exceeds {limit} {what}")]
    SkillLimit {
        /// Skill that exceeded the bound.
        skill: String,
        /// Configured bound.
        limit: u64,
        /// What the bound limits.
        what: &'static str,
    },
    /// The catalog exceeded a configured bound.
    #[error("skill catalog exceeds {limit} {what}")]
    Limit {
        /// Configured bound.
        limit: usize,
        /// What the bound limits.
        what: &'static str,
    },
}

/// A snapshot catalog. `skills/get`, `resources/read`, and directory reads all
/// resolve through these same maps.
#[derive(Clone, Debug, Default)]
pub struct SkillCatalog {
    skills: Vec<Skill>,
    skill_index: BTreeMap<String, usize>,
    files: BTreeMap<String, CatalogFile>,
    directories: BTreeMap<String, DirectoryEntry>,
}

impl SkillCatalog {
    /// Index every `SKILL.md` under `root`.
    ///
    /// If `root` itself is a skill directory, its name is `root`'s final path
    /// segment and the whole tree is one skill namespace. Otherwise each
    /// subdirectory is a top-level skill, and nested `SKILL.md` files are
    /// published as ordinary flat entries.
    ///
    /// Symlinks and special files are skipped; a URI never resolves through a
    /// filesystem join, so traversal cannot escape `root`.
    ///
    /// # Errors
    /// Returns [`CatalogError`] when the tree cannot be read, a `SKILL.md` is
    /// invalid, or the configured catalog bounds are exceeded.
    pub fn from_dir(root: impl AsRef<Path>) -> Result<Self, CatalogError> {
        Self::from_dir_bounded(root, DEFAULT_MAX_FILES, DEFAULT_MAX_DEPTH)
    }

    /// [`from_dir`](Self::from_dir) with explicit file and depth bounds.
    ///
    /// # Errors
    /// Returns [`CatalogError`] when the tree cannot be read, a `SKILL.md` is
    /// invalid, or `max_files` / `max_depth` is exceeded.
    pub fn from_dir_bounded(
        root: impl AsRef<Path>,
        max_files: usize,
        max_depth: usize,
    ) -> Result<Self, CatalogError> {
        Self::from_dir_with_limits(root, max_files, max_depth, SkillLimits::default())
    }

    /// [`from_dir`](Self::from_dir) with explicit catalog and per-skill
    /// bounds.
    ///
    /// # Errors
    /// Returns [`CatalogError`] when the tree cannot be read, a `SKILL.md` is
    /// invalid, or any configured bound is exceeded.
    pub fn from_dir_with_limits(
        root: impl AsRef<Path>,
        max_files: usize,
        max_depth: usize,
        skill_limits: SkillLimits,
    ) -> Result<Self, CatalogError> {
        let root = root.as_ref();
        // Use symlink_metadata so a symlinked root/SKILL.md matches `walk()`,
        // which skips symlinks rather than following them.
        let root_is_skill =
            std::fs::symlink_metadata(root.join("SKILL.md")).is_ok_and(|meta| meta.is_file());
        let root_name = root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("skill")
            .to_owned();

        let mut raw_files = BTreeMap::<String, Vec<u8>>::new();
        let mut raw_dirs = BTreeSet::<String>::new();
        walk(
            root,
            root,
            max_files,
            max_depth,
            skill_limits.max_bytes,
            0,
            &mut raw_files,
            &mut raw_dirs,
        )?;

        let uri_for = |relative: &str| -> String {
            if root_is_skill {
                if relative.is_empty() {
                    format!("skill://{root_name}")
                } else {
                    format!("skill://{root_name}/{relative}")
                }
            } else {
                format!("skill://{relative}")
            }
        };

        let mut files = BTreeMap::new();
        let mut skill_md_entries = Vec::new();
        for (relative, bytes) in raw_files {
            let uri = uri_for(&relative);
            if let Some(prefix) = relative.strip_suffix("SKILL.md") {
                let skill_dir = match prefix.strip_suffix('/') {
                    Some(dir) => Some(dir.to_owned()),
                    None if prefix.is_empty() => Some(String::new()),
                    None => None,
                };
                if let Some(skill_dir) = skill_dir {
                    skill_md_entries.push((skill_dir, uri.clone()));
                }
            }
            files.insert(uri.clone(), CatalogFile::inferred(uri, bytes));
        }
        let mut directories = BTreeMap::new();
        for relative in &raw_dirs {
            let uri = uri_for(relative);
            let name = uri.rsplit('/').next().unwrap_or(&uri).to_owned();
            directories.insert(
                uri.clone(),
                DirectoryEntry {
                    uri,
                    name,
                    mime_type: DIRECTORY_MIME_TYPE.to_owned(),
                    size: None,
                },
            );
        }

        let mut skills = Vec::new();
        for (skill_dir, uri) in skill_md_entries {
            let path = root.join(&skill_dir);
            let frontmatter = frontmatter::parse(&files[&uri].bytes)
                .map_err(|source| CatalogError::Frontmatter { path, source })?;
            let name = frontmatter
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let skill_path = if root_is_skill {
                if skill_dir.is_empty() {
                    root_name.clone()
                } else {
                    format!("{root_name}/{skill_dir}")
                }
            } else {
                skill_dir
            };
            let segment = skill_path.rsplit('/').next().unwrap_or(&skill_path);
            if name != segment {
                return Err(CatalogError::NameMismatch {
                    uri,
                    name,
                    segment: segment.to_owned(),
                });
            }
            let manifest = build_manifest_for(&files, &uri);
            check_skill_limits(&uri, &manifest, skill_limits)?;
            skills.push(Skill::new(uri, frontmatter).with_resources(manifest));
        }
        skills.sort_by(|a, b| a.uri.cmp(&b.uri));
        let mut catalog = Self {
            skills,
            skill_index: BTreeMap::new(),
            files,
            directories,
        };
        catalog.reindex()?;
        Ok(catalog)
    }

    /// Start an in-code catalog.
    #[must_use]
    pub fn builder() -> SkillCatalogBuilder {
        SkillCatalogBuilder::default()
    }

    /// Every skill, sorted by URI.
    #[must_use]
    pub fn skills(&self) -> &[Skill] {
        &self.skills
    }

    /// The entry for `uri`, which must be a skill's `SKILL.md` URI.
    #[must_use]
    pub fn get(&self, uri: &str) -> Option<&Skill> {
        self.skill_index.get(uri).map(|index| &self.skills[*index])
    }

    /// The file served at `uri`.
    #[must_use]
    pub fn file(&self, uri: &str) -> Option<&CatalogFile> {
        self.files.get(uri)
    }

    /// A directory entry for `uri`.
    #[must_use]
    pub fn directory(&self, uri: &str) -> Option<&DirectoryEntry> {
        self.directories.get(uri)
    }

    /// Direct children of directory `uri`, sorted by URI. `None` when `uri`
    /// does not exist or is not a directory.
    #[must_use]
    pub fn read_directory(&self, uri: &str) -> Option<Vec<DirectoryEntry>> {
        self.directories.get(uri)?;
        let mut entries = Vec::new();
        for (file_uri, file) in &self.files {
            if parent_uri(file_uri) == Some(uri) {
                entries.push(DirectoryEntry {
                    uri: file_uri.clone(),
                    name: file_uri.rsplit('/').next().unwrap_or(file_uri).to_owned(),
                    mime_type: file.mime_type.clone(),
                    size: Some(file.bytes.len() as u64),
                });
            }
        }
        for (dir_uri, dir) in &self.directories {
            if parent_uri(dir_uri) == Some(uri) {
                entries.push(dir.clone());
            }
        }
        entries.sort_by(|a, b| a.uri.cmp(&b.uri));
        Some(entries)
    }

    /// Whether `uri` names a file in this catalog.
    #[must_use]
    pub fn contains_file(&self, uri: &str) -> bool {
        self.files.contains_key(uri)
    }

    /// Whether `uri` names a directory in this catalog.
    #[must_use]
    pub fn contains_directory(&self, uri: &str) -> bool {
        self.directories.contains_key(uri)
    }

    fn reindex(&mut self) -> Result<(), CatalogError> {
        self.skill_index.clear();
        for (index, skill) in self.skills.iter().enumerate() {
            if self.skill_index.insert(skill.uri.clone(), index).is_some() {
                return Err(CatalogError::DuplicateSkill(skill.uri.clone()));
            }
        }
        for skill in &self.skills {
            let name = skill.name().ok_or_else(|| CatalogError::FrontmatterField {
                uri: skill.uri.clone(),
                field: "name",
            })?;
            if skill.description().is_none() {
                return Err(CatalogError::FrontmatterField {
                    uri: skill.uri.clone(),
                    field: "description",
                });
            }
            let Some(root) = skill.uri.strip_suffix("/SKILL.md") else {
                return Err(CatalogError::SkillUri(skill.uri.clone()));
            };
            if !is_safe_uri(&skill.uri) {
                return Err(CatalogError::SkillUri(skill.uri.clone()));
            }
            let segment = root.rsplit('/').next().unwrap_or(root);
            if name != segment {
                return Err(CatalogError::NameMismatch {
                    uri: skill.uri.clone(),
                    name: name.to_owned(),
                    segment: segment.to_owned(),
                });
            }
            let Some(skill_md) = self.files.get(&skill.uri) else {
                return Err(CatalogError::MissingSkillMd(skill.uri.clone()));
            };
            let served = frontmatter::parse(&skill_md.bytes).map_err(|source| {
                CatalogError::Frontmatter {
                    path: PathBuf::from(&skill.uri),
                    source,
                }
            })?;
            if served != skill.frontmatter {
                return Err(CatalogError::FrontmatterMismatch(skill.uri.clone()));
            }
            if let SkillResources::Manifest(resources) = &skill.resources {
                let prefix = skill_prefix(&skill.uri);
                let expected: BTreeSet<&str> = match &prefix {
                    Some(prefix) => self
                        .files
                        .range::<str, _>((
                            std::ops::Bound::Included(prefix.as_str()),
                            std::ops::Bound::Unbounded,
                        ))
                        .map(|(uri, _)| uri.as_str())
                        .take_while(|uri| uri.starts_with(prefix.as_str()))
                        .filter(|uri| uri.len() > prefix.len())
                        .collect(),
                    None => BTreeSet::new(),
                };
                let mut actual = BTreeSet::new();
                for resource in resources {
                    let Some(file) = self.files.get(&resource.uri) else {
                        return Err(CatalogError::MissingFile {
                            skill: skill.uri.clone(),
                            uri: resource.uri.clone(),
                        });
                    };
                    if !actual.insert(resource.uri.as_str()) {
                        return Err(CatalogError::IncompleteManifest {
                            skill: skill.uri.clone(),
                            uri: resource.uri.clone(),
                            reason: "the file is listed twice",
                        });
                    }
                    if !expected.contains(resource.uri.as_str()) {
                        return Err(CatalogError::IncompleteManifest {
                            skill: skill.uri.clone(),
                            uri: resource.uri.clone(),
                            reason: "the file is outside the skill",
                        });
                    }
                    if resource.size != file.bytes.len() as u64 {
                        return Err(CatalogError::IncompleteManifest {
                            skill: skill.uri.clone(),
                            uri: resource.uri.clone(),
                            reason: "the size does not match the served bytes",
                        });
                    }
                    if resource.digest != file.digest() {
                        return Err(CatalogError::IncompleteManifest {
                            skill: skill.uri.clone(),
                            uri: resource.uri.clone(),
                            reason: "the digest does not match the served bytes",
                        });
                    }
                }
                if let Some(uri) = expected.difference(&actual).next() {
                    return Err(CatalogError::IncompleteManifest {
                        skill: skill.uri.clone(),
                        uri: (*uri).to_owned(),
                        reason: "the file is missing from the manifest",
                    });
                }
            }
        }
        Ok(())
    }
}

fn check_skill_limits(
    skill: &str,
    resources: &[SkillResource],
    limits: SkillLimits,
) -> Result<(), CatalogError> {
    if resources.len() > limits.max_files {
        return Err(CatalogError::SkillLimit {
            skill: skill.to_owned(),
            limit: limits.max_files as u64,
            what: "files",
        });
    }
    let bytes = resources
        .iter()
        .fold(0u64, |total, resource| total.saturating_add(resource.size));
    if bytes > limits.max_bytes {
        return Err(CatalogError::SkillLimit {
            skill: skill.to_owned(),
            limit: limits.max_bytes,
            what: "bytes",
        });
    }
    Ok(())
}

/// Builder for an in-code catalog.
#[derive(Default)]
pub struct SkillCatalogBuilder {
    skills: Vec<Skill>,
    files: BTreeMap<String, CatalogFile>,
    directories: BTreeMap<String, DirectoryEntry>,
    skill_limits: SkillLimits,
}

impl SkillCatalogBuilder {
    /// Add a skill entry.
    #[must_use]
    pub fn skill(mut self, skill: Skill) -> Self {
        self.skills.push(skill);
        self
    }

    /// Add a file, inferring its MIME type from the URI.
    #[must_use]
    pub fn file(mut self, uri: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
        let uri = uri.into();
        self.files
            .insert(uri.clone(), CatalogFile::inferred(uri, bytes.into()));
        self
    }

    /// Add a file with an explicit MIME type.
    #[must_use]
    pub fn file_with_mime(
        mut self,
        uri: impl Into<String>,
        mime_type: impl Into<String>,
        bytes: impl Into<Vec<u8>>,
    ) -> Self {
        let uri = uri.into();
        self.files
            .insert(uri.clone(), CatalogFile::new(uri, mime_type, bytes.into()));
        self
    }

    /// Add a directory resource.
    #[must_use]
    pub fn directory(mut self, uri: impl Into<String>) -> Self {
        let uri = uri.into();
        let name = uri.rsplit('/').next().unwrap_or(&uri).to_owned();
        self.directories.insert(
            uri.clone(),
            DirectoryEntry {
                uri,
                name,
                mime_type: DIRECTORY_MIME_TYPE.to_owned(),
                size: None,
            },
        );
        self
    }

    /// Set the per-skill file and byte bounds (defaults 512 files / 16 MiB).
    #[must_use]
    pub fn with_skill_limits(mut self, limits: SkillLimits) -> Self {
        self.skill_limits = limits;
        self
    }

    /// Build the catalog, validating names, duplicate URIs, and manifests.
    ///
    /// # Errors
    /// Returns [`CatalogError`] for duplicate or malformed entries, incomplete
    /// manifests, and configured skill-limit violations.
    pub fn build(mut self) -> Result<SkillCatalog, CatalogError> {
        for uri in self.files.keys() {
            if !is_safe_uri(uri) {
                return Err(CatalogError::SkillUri(uri.clone()));
            }
            add_directory_ancestors(&mut self.directories, uri);
        }
        for uri in self.directories.keys().cloned().collect::<Vec<_>>() {
            if !is_safe_uri(&uri) {
                return Err(CatalogError::SkillUri(uri));
            }
            add_directory_ancestors(&mut self.directories, &uri);
        }
        let mut skills = std::mem::take(&mut self.skills);
        for skill in &mut skills {
            if let SkillResources::Manifest(resources) = &skill.resources
                && resources.is_empty()
            {
                let manifest = build_manifest_for(&self.files, &skill.uri);
                skill.resources = SkillResources::Manifest(manifest);
            }
            if let SkillResources::Manifest(resources) = &skill.resources {
                check_skill_limits(&skill.uri, resources, self.skill_limits)?;
            }
        }
        skills.sort_by(|a, b| a.uri.cmp(&b.uri));
        let mut catalog = SkillCatalog {
            skills,
            skill_index: BTreeMap::new(),
            files: self.files,
            directories: self.directories,
        };
        catalog.reindex()?;
        Ok(catalog)
    }
}

/// SHA-256 digest in the extension's `sha256:<hex>` form.
#[must_use]
pub fn digest_of(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(7 + digest.len() * 2);
    out.push_str("sha256:");
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// MIME type inferred from a URI's extension.
#[must_use]
pub fn mime_for_uri(uri: &str) -> &'static str {
    let path = uri.split(['?', '#']).next().unwrap_or(uri);
    let extension = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match extension.as_str() {
        "md" | "markdown" => SKILL_MIME_TYPE,
        "txt" | "text" => "text/plain",
        "json" => "application/json",
        "yaml" | "yml" => "application/yaml",
        "toml" => "application/toml",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "ts" => "text/plain",
        "py" => "text/x-python",
        "rs" => "text/x-rust",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "csv" => "text/csv",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

/// Whether `mime` is safe to return as `ResourceContents::Text`.
#[must_use]
pub fn is_text_mime(mime: &str) -> bool {
    mime.starts_with("text/")
        || matches!(
            mime,
            "application/json"
                | "application/yaml"
                | "application/toml"
                | "application/xml"
                | "application/javascript"
                | "image/svg+xml"
        )
}

fn parent_uri(uri: &str) -> Option<&str> {
    let (scheme, rest) = uri.split_once("://")?;
    let (parent, _) = rest.rsplit_once('/')?;
    Some(&uri[..scheme.len() + 3 + parent.len()])
}

fn add_directory_ancestors(directories: &mut BTreeMap<String, DirectoryEntry>, uri: &str) {
    let mut child = uri;
    while let Some(parent) = parent_uri(child) {
        directories
            .entry(parent.to_owned())
            .or_insert_with(|| DirectoryEntry {
                uri: parent.to_owned(),
                name: parent.rsplit('/').next().unwrap_or(parent).to_owned(),
                mime_type: DIRECTORY_MIME_TYPE.to_owned(),
                size: None,
            });
        child = parent;
    }
}

fn is_safe_uri(uri: &str) -> bool {
    if uri.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let path = uri.split(['?', '#']).next().unwrap_or(uri);
    let rest = path
        .split_once("://")
        .map_or(path, |(_, remainder)| remainder);
    !rest
        .split('/')
        .any(|segment| segment == "." || segment == "..")
}

fn skill_prefix(skill_md_uri: &str) -> Option<String> {
    let root = skill_md_uri.strip_suffix("/SKILL.md")?;
    let mut prefix = String::with_capacity(root.len() + 1);
    prefix.push_str(root);
    prefix.push('/');
    Some(prefix)
}

fn build_manifest_for(
    files: &BTreeMap<String, CatalogFile>,
    skill_md_uri: &str,
) -> Vec<SkillResource> {
    let Some(prefix) = skill_prefix(skill_md_uri) else {
        return Vec::new();
    };
    let mut manifest = Vec::new();
    for (file_uri, file) in files.range::<str, _>((
        std::ops::Bound::Included(prefix.as_str()),
        std::ops::Bound::Unbounded,
    )) {
        if !file_uri.starts_with(prefix.as_str()) {
            break;
        }
        if file_uri.len() > prefix.len() {
            manifest.push(SkillResource {
                uri: file_uri.clone(),
                digest: file.digest(),
                size: file.bytes.len() as u64,
            });
        }
    }
    manifest
}

fn read_file_bounded(
    path: &Path,
    relative: &str,
    max_file_bytes: u64,
) -> Result<Vec<u8>, CatalogError> {
    use std::io::Read as _;
    let file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(CatalogError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("`{relative}` is not a regular file"),
        )));
    }
    if max_file_bytes < u64::MAX && meta.len() > max_file_bytes {
        return Err(CatalogError::SkillLimit {
            skill: relative.to_owned(),
            limit: max_file_bytes,
            what: "bytes",
        });
    }
    let mut bytes = Vec::with_capacity(meta.len().min(64 * 1024) as usize);
    let read_cap = if max_file_bytes < u64::MAX {
        max_file_bytes.saturating_add(1)
    } else {
        u64::MAX
    };
    file.take(read_cap).read_to_end(&mut bytes)?;
    if max_file_bytes < u64::MAX && bytes.len() as u64 > max_file_bytes {
        return Err(CatalogError::SkillLimit {
            skill: relative.to_owned(),
            limit: max_file_bytes,
            what: "bytes",
        });
    }
    Ok(bytes)
}

#[allow(clippy::too_many_arguments)]
fn walk(
    root: &Path,
    dir: &Path,
    max_files: usize,
    max_depth: usize,
    max_file_bytes: u64,
    depth: usize,
    files: &mut BTreeMap<String, Vec<u8>>,
    dirs: &mut BTreeSet<String>,
) -> Result<(), CatalogError> {
    if depth > max_depth {
        return Err(CatalogError::Limit {
            limit: max_depth,
            what: "directory depth",
        });
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .components()
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        if file_type.is_dir() {
            dirs.insert(relative.clone());
            walk(
                root,
                &path,
                max_files,
                max_depth,
                max_file_bytes,
                depth + 1,
                files,
                dirs,
            )?;
        } else if file_type.is_file() {
            if files.len() >= max_files {
                return Err(CatalogError::Limit {
                    limit: max_files,
                    what: "files",
                });
            }
            files.insert(
                relative.clone(),
                read_file_bounded(&path, &relative, max_file_bytes)?,
            );
        }
    }
    Ok(())
}
