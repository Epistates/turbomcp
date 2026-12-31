//! Skill catalogs: the bytes and metadata a `SkillsExtension`
//! serves. Directory-backed and in-code catalogs share one resolver, so
//! `skills/get`, `resources/read`, and directory reads can never disagree.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;
use turbomcp_protocol::neutral;

use crate::frontmatter::{self, FrontmatterError};
use crate::safe_fs::{DirHandle, EntryKind};
use crate::wire::{
    self, DIRECTORY_MIME_TYPE, SKILL_MIME_TYPE, Skill, SkillResource, SkillResources,
    is_valid_skill_name,
};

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

/// Limits and publication policy for a directory snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectoryOptions {
    /// Regular files visited, including files outside skills.
    pub max_files: usize,
    /// Subdirectories visited, including empty directories.
    pub max_directories: usize,
    /// Maximum directory depth below the root.
    pub max_depth: usize,
    /// Total raw file bytes, counting nested files once (default 64 MiB).
    pub max_bytes: u64,
    /// Limits on each skill including all descendants.
    pub skill_limits: SkillLimits,
    /// Also serve files outside every skill. Only enable for a dedicated public tree.
    pub include_unlisted: bool,
}

impl Default for DirectoryOptions {
    fn default() -> Self {
        Self {
            max_files: DEFAULT_MAX_FILES,
            max_directories: DEFAULT_MAX_FILES,
            max_depth: DEFAULT_MAX_DEPTH,
            max_bytes: 64 * 1024 * 1024,
            skill_limits: SkillLimits::default(),
            include_unlisted: false,
        }
    }
}

/// Directory snapshot policy extending [`DirectoryOptions`] with
/// hidden-entry controls without breaking 4.0.x struct literals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DirectoryPolicy {
    options: DirectoryOptions,
    include_hidden: bool,
}

impl DirectoryPolicy {
    /// Wrap `options`, excluding dot-prefixed entries (`.env`, `.git`,
    /// `.npmrc`, …) by default.
    #[must_use]
    pub const fn new(options: DirectoryOptions) -> Self {
        Self {
            options,
            include_hidden: false,
        }
    }

    /// Control whether dot-prefixed entries (`.env`, `.git`, `.npmrc`, …) are
    /// traversed and published. Defaults to `false`.
    #[must_use]
    pub const fn with_include_hidden(mut self, include_hidden: bool) -> Self {
        self.include_hidden = include_hidden;
        self
    }

    /// Underlying directory limits and publication flags.
    #[must_use]
    pub const fn options(&self) -> DirectoryOptions {
        self.options
    }

    /// Whether dot-prefixed entries are traversed and published.
    #[must_use]
    pub const fn include_hidden(&self) -> bool {
        self.include_hidden
    }
}

impl From<DirectoryOptions> for DirectoryPolicy {
    fn from(options: DirectoryOptions) -> Self {
        Self::new(options)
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
    /// `frontmatter.name` violates Agent Skills naming rules (1–64 lowercase
    /// letters/digits and single internal hyphens).
    #[error("skill `{uri}` has invalid Agent Skills name `{name}`")]
    InvalidSkillName {
        /// URI of the skill.
        uri: String,
        /// Rejected skill name.
        name: String,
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

#[derive(Clone, Debug)]
struct DirectorySource {
    root: PathBuf,
    policy: DirectoryPolicy,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CatalogSnapshot {
    pub(crate) skills: Vec<Skill>,
    skill_index: BTreeMap<String, usize>,
    pub(crate) files: BTreeMap<String, CatalogFile>,
    pub(crate) directories: BTreeMap<String, DirectoryEntry>,
}

impl CatalogSnapshot {
    pub(crate) fn get(&self, uri: &str) -> Option<&Skill> {
        self.skill_index.get(uri).map(|index| &self.skills[*index])
    }

    pub(crate) fn file(&self, uri: &str) -> Option<&CatalogFile> {
        self.files.get(uri)
    }

    pub(crate) fn directory(&self, uri: &str) -> Option<&DirectoryEntry> {
        self.directories.get(uri)
    }

    pub(crate) fn read_directory(&self, uri: &str) -> Option<Vec<DirectoryEntry>> {
        self.directories.get(uri)?;
        let mut entries = Vec::new();
        for (file_uri, file) in &self.files {
            if parent_uri(file_uri) == Some(uri) {
                entries.push(DirectoryEntry {
                    uri: file_uri.clone(),
                    name: display_name_for_uri(file_uri),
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

    pub(crate) fn contains_file(&self, uri: &str) -> bool {
        self.files.contains_key(uri)
    }

    pub(crate) fn contains_directory(&self, uri: &str) -> bool {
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
            let name = skill
                .name()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| CatalogError::FrontmatterField {
                    uri: skill.uri.clone(),
                    field: "name",
                })?;
            if skill
                .description()
                .filter(|s| !s.trim().is_empty())
                .is_none()
            {
                return Err(CatalogError::FrontmatterField {
                    uri: skill.uri.clone(),
                    field: "description",
                });
            }
            if !is_valid_skill_name(name) {
                return Err(CatalogError::InvalidSkillName {
                    uri: skill.uri.clone(),
                    name: name.to_owned(),
                });
            }
            let Some(root) = skill.uri.strip_suffix("/SKILL.md") else {
                return Err(CatalogError::SkillUri(skill.uri.clone()));
            };
            if !wire::is_safe_uri(&skill.uri) {
                return Err(CatalogError::SkillUri(skill.uri.clone()));
            }
            let raw_segment = root.rsplit('/').next().unwrap_or(root);
            let segment = wire::percent_decode_segment(raw_segment)
                .ok_or_else(|| CatalogError::SkillUri(skill.uri.clone()))?;
            if name != segment {
                return Err(CatalogError::NameMismatch {
                    uri: skill.uri.clone(),
                    name: name.to_owned(),
                    segment,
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
                let expected: BTreeSet<&str> = skill_files(&self.files, &skill.uri)
                    .map(|file| file.uri.as_str())
                    .collect();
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

struct CatalogState {
    snapshot: RwLock<Arc<CatalogSnapshot>>,
    source: Option<DirectorySource>,
    reload_gate: Mutex<()>,
}

/// A snapshot catalog. `skills/get`, `resources/read`, and directory reads all
/// resolve through one atomic snapshot. Clones share the same backing store,
/// so calling [`SkillCatalog::reload`] updates every clone (including a
/// running `SkillsExtension`) atomically.
#[derive(Clone)]
pub struct SkillCatalog {
    inner: Arc<CatalogState>,
}

impl std::panic::UnwindSafe for SkillCatalog {}
impl std::panic::RefUnwindSafe for SkillCatalog {}

impl Default for SkillCatalog {
    fn default() -> Self {
        Self::from_snapshot(CatalogSnapshot::default(), None)
    }
}

impl core::fmt::Debug for SkillCatalog {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let snap = self.snapshot();
        f.debug_struct("SkillCatalog")
            .field("skills", &snap.skills.len())
            .field("files", &snap.files.len())
            .field("directories", &snap.directories.len())
            .field("reloadable", &self.inner.source.is_some())
            .finish()
    }
}

impl SkillCatalog {
    fn from_snapshot(snapshot: CatalogSnapshot, source: Option<DirectorySource>) -> Self {
        Self {
            inner: Arc::new(CatalogState {
                snapshot: RwLock::new(Arc::new(snapshot)),
                source,
                reload_gate: Mutex::new(()),
            }),
        }
    }

    pub(crate) fn snapshot(&self) -> Arc<CatalogSnapshot> {
        Arc::clone(&self.inner.snapshot.read())
    }

    /// Index every `SKILL.md` under `root`.
    ///
    /// If `root` itself is a skill directory, its name is `root`'s final path
    /// segment and the whole tree is one skill namespace. Otherwise each
    /// subdirectory is a top-level skill, and nested `SKILL.md` files are
    /// published as ordinary flat entries.
    ///
    /// Only regular, non-hidden files in a directory containing a regular
    /// `SKILL.md` or its descendants are published. Symlinks, FIFOs, sockets,
    /// special files, and dot-prefixed entries are skipped. Traversal and reads
    /// use descriptor-relative no-follow opens, and reads after publication
    /// use the in-memory snapshot.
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
        Self::from_dir_with_options(
            root,
            DirectoryOptions {
                max_files,
                max_depth,
                skill_limits,
                ..DirectoryOptions::default()
            },
        )
    }

    /// Snapshot a directory using an explicit publication policy (excluding
    /// dot-prefixed entries by default).
    ///
    /// # Errors
    /// Returns [`CatalogError`] for I/O or validation errors, non-UTF-8
    /// entry names, or when traversal or reading exceeds a configured bound.
    pub fn from_dir_with_options(
        root: impl AsRef<Path>,
        options: DirectoryOptions,
    ) -> Result<Self, CatalogError> {
        Self::from_dir_with_policy(root, DirectoryPolicy::new(options))
    }

    /// Snapshot a directory using an explicit [`DirectoryPolicy`].
    ///
    /// # Errors
    /// Returns [`CatalogError`] for I/O or validation errors, non-UTF-8
    /// entry names, or when traversal or reading exceeds a configured bound.
    pub fn from_dir_with_policy(
        root: impl AsRef<Path>,
        policy: DirectoryPolicy,
    ) -> Result<Self, CatalogError> {
        let root = root.as_ref();
        let snapshot = load_dir_snapshot(root, policy)?;
        Ok(Self::from_snapshot(
            snapshot,
            Some(DirectorySource {
                root: root.to_path_buf(),
                policy,
            }),
        ))
    }

    /// Atomically re-index the backing directory if this catalog was
    /// constructed from a directory.
    ///
    /// Returns `Ok(true)` when the snapshot changed and was swapped in, or
    /// `Ok(false)` when the directory contents are unchanged or the catalog
    /// was constructed in memory via [`SkillCatalog::builder`]. If reloading
    /// fails, the previous snapshot remains active untouched.
    ///
    /// # Errors
    /// Propagates any [`CatalogError`] produced while re-indexing the
    /// directory.
    pub fn reload(&self) -> Result<bool, CatalogError> {
        let Some(source) = &self.inner.source else {
            return Ok(false);
        };
        let _guard = self.inner.reload_gate.lock();
        let next = load_dir_snapshot(&source.root, source.policy)?;
        let mut current = self.inner.snapshot.write();
        if **current == next {
            return Ok(false);
        }
        *current = Arc::new(next);
        Ok(true)
    }

    /// Start an in-code catalog.
    #[must_use]
    pub fn builder() -> SkillCatalogBuilder {
        SkillCatalogBuilder::default()
    }

    /// Every skill, sorted by URI.
    #[must_use]
    pub fn skills(&self) -> Vec<Skill> {
        self.snapshot().skills.clone()
    }

    /// `SKILL.md` descriptors suitable for advertising in `resources/list`
    /// (carrying frontmatter `name`, `description`, `text/markdown`, and byte
    /// size).
    #[must_use]
    pub fn listed_resources(&self) -> Vec<neutral::Resource> {
        let snap = self.snapshot();
        snap.skills
            .iter()
            .map(|skill| {
                let name = skill.name().unwrap_or(&skill.uri).to_owned();
                let mut resource =
                    neutral::Resource::new(skill.uri.clone(), name).with_mime_type(SKILL_MIME_TYPE);
                resource.description = skill.description().map(str::to_owned);
                if let Some(file) = snap.files.get(&skill.uri) {
                    resource = resource.with_size(file.bytes.len() as u64);
                }
                resource
            })
            .collect()
    }

    /// The entry for `uri`, which must be a skill's `SKILL.md` URI.
    #[must_use]
    pub fn get(&self, uri: &str) -> Option<Skill> {
        self.snapshot().get(uri).cloned()
    }

    /// The file served at `uri`.
    #[must_use]
    pub fn file(&self, uri: &str) -> Option<CatalogFile> {
        self.snapshot().file(uri).cloned()
    }

    /// A directory entry for `uri`.
    #[must_use]
    pub fn directory(&self, uri: &str) -> Option<DirectoryEntry> {
        self.snapshot().directory(uri).cloned()
    }

    /// Direct children of directory `uri`, sorted by URI. `None` when `uri`
    /// does not exist or is not a directory.
    #[must_use]
    pub fn read_directory(&self, uri: &str) -> Option<Vec<DirectoryEntry>> {
        self.snapshot().read_directory(uri)
    }

    /// Whether `uri` names a file in this catalog.
    #[must_use]
    pub fn contains_file(&self, uri: &str) -> bool {
        self.snapshot().contains_file(uri)
    }

    /// Whether `uri` names a directory in this catalog.
    #[must_use]
    pub fn contains_directory(&self, uri: &str) -> bool {
        self.snapshot().contains_directory(uri)
    }
}

fn load_dir_snapshot(
    root: &Path,
    policy: DirectoryPolicy,
) -> Result<CatalogSnapshot, CatalogError> {
    let options = policy.options;
    let root_dir = DirHandle::open_root(root)?;
    let mut paths = BTreeSet::new();
    let mut raw_dirs = BTreeSet::new();
    walk(&root_dir, "", &policy, 0, &mut paths, &mut raw_dirs)?;
    let root_is_skill = paths.contains("SKILL.md");
    let root_name = root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("skill")
        .to_owned();
    let encoded_root = wire::percent_encode_segment(&root_name);

    let encode_relative = |relative: &str| -> String {
        relative
            .split('/')
            .map(wire::percent_encode_segment)
            .collect::<Vec<_>>()
            .join("/")
    };

    let uri_for = |relative: &str| -> String {
        if root_is_skill {
            if relative.is_empty() {
                format!("skill://{encoded_root}")
            } else {
                format!("skill://{encoded_root}/{}", encode_relative(relative))
            }
        } else {
            format!("skill://{}", encode_relative(relative))
        }
    };

    let mut files = BTreeMap::new();
    // Every inner skill is a subset of the outermost one and has the
    // same limits. Charge only that outer skill and the global budget.
    let mut remaining = options.max_bytes;
    let mut budgets = BTreeMap::new();
    let mut markers = Vec::new();
    for relative in &paths {
        if let Some(prefix) = relative.strip_suffix("SKILL.md")
            && (prefix.is_empty() || prefix.ends_with('/'))
        {
            markers.push(relative);
            budgets.insert(prefix, (uri_for(relative), options.skill_limits));
        }
    }
    for relative in &paths {
        let budget = outer_skill(relative, &budgets).and_then(|key| budgets.get_mut(key));
        if budget.is_none() && !options.include_unlisted {
            continue;
        }
        let Some(bytes) = read_file(&root_dir, relative, &options, &mut remaining, budget)? else {
            continue;
        };
        let uri = uri_for(relative);
        files.insert(uri.clone(), CatalogFile::inferred(uri, bytes));
    }
    let mut directories = BTreeMap::new();
    for uri in files.keys() {
        add_directory_ancestors(&mut directories, uri);
    }
    for relative in &raw_dirs {
        if !options.include_unlisted && outer_skill(&format!("{relative}/"), &budgets).is_none() {
            continue;
        }
        let uri = uri_for(relative);
        let name = display_name_for_uri(&uri);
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
    for relative in markers {
        let skill_dir = relative.strip_suffix("/SKILL.md").unwrap_or("");
        let path = root.join(skill_dir);
        let uri = uri_for(relative);
        let Some(skill_md) = files.get(&uri) else {
            // `SKILL.md` vanished or became a non-regular file between walk
            // and open; do not publish an incomplete skill.
            continue;
        };
        let frontmatter = frontmatter::parse(&skill_md.bytes)
            .map_err(|source| CatalogError::Frontmatter { path, source })?;
        let name = frontmatter
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if !is_valid_skill_name(&name) {
            return Err(CatalogError::InvalidSkillName { uri, name });
        }
        let skill_path = if root_is_skill {
            if skill_dir.is_empty() {
                root_name.clone()
            } else {
                format!("{root_name}/{skill_dir}")
            }
        } else {
            skill_dir.to_owned()
        };
        let segment = skill_path.rsplit('/').next().unwrap_or(&skill_path);
        if name != segment {
            return Err(CatalogError::NameMismatch {
                uri,
                name,
                segment: segment.to_owned(),
            });
        }
        let manifest = build_manifest(&files, &uri);
        skills.push(Skill::new(uri, frontmatter).with_resources(manifest));
    }
    skills.sort_by(|a, b| a.uri.cmp(&b.uri));
    let mut snapshot = CatalogSnapshot {
        skills,
        skill_index: BTreeMap::new(),
        files,
        directories,
    };
    snapshot.reindex()?;
    Ok(snapshot)
}

fn check_skill_limits(
    skill: &str,
    files: &BTreeMap<String, CatalogFile>,
    limits: SkillLimits,
) -> Result<(), CatalogError> {
    if !skill.ends_with("/SKILL.md") {
        return Err(CatalogError::SkillUri(skill.to_owned()));
    }
    // Measure what the catalog actually serves, including dynamic skills.
    let (count, bytes) = skill_files(files, skill).fold((0usize, 0u64), |(count, bytes), file| {
        (count + 1, bytes.saturating_add(file.bytes.len() as u64))
    });
    if count > limits.max_files {
        return Err(CatalogError::SkillLimit {
            skill: skill.to_owned(),
            limit: limits.max_files as u64,
            what: "files",
        });
    }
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
        let name = display_name_for_uri(&uri);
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
            if !wire::is_safe_uri(uri) {
                return Err(CatalogError::SkillUri(uri.clone()));
            }
            add_directory_ancestors(&mut self.directories, uri);
        }
        for uri in self.directories.keys().cloned().collect::<Vec<_>>() {
            if !wire::is_safe_uri(&uri) {
                return Err(CatalogError::SkillUri(uri));
            }
            add_directory_ancestors(&mut self.directories, &uri);
        }
        let mut skills = std::mem::take(&mut self.skills);
        for skill in &mut skills {
            check_skill_limits(&skill.uri, &self.files, self.skill_limits)?;
            if let SkillResources::Manifest(resources) = &mut skill.resources
                && resources.is_empty()
            {
                *resources = build_manifest(&self.files, &skill.uri);
            }
        }
        skills.sort_by(|a, b| a.uri.cmp(&b.uri));
        let mut snapshot = CatalogSnapshot {
            skills,
            skill_index: BTreeMap::new(),
            files: self.files,
            directories: self.directories,
        };
        snapshot.reindex()?;
        Ok(SkillCatalog::from_snapshot(snapshot, None))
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

fn display_name_for_uri(uri: &str) -> String {
    let raw = uri.rsplit('/').next().unwrap_or(uri);
    wire::percent_decode_segment(raw).unwrap_or_else(|| raw.to_owned())
}

fn add_directory_ancestors(directories: &mut BTreeMap<String, DirectoryEntry>, uri: &str) {
    let mut child = uri;
    while let Some(parent) = parent_uri(child) {
        directories
            .entry(parent.to_owned())
            .or_insert_with(|| DirectoryEntry {
                uri: parent.to_owned(),
                name: display_name_for_uri(parent),
                mime_type: DIRECTORY_MIME_TYPE.to_owned(),
                size: None,
            });
        child = parent;
    }
}

// Descendants are contiguous in URI order. Include the slash in the prefix
// so sibling names such as "reports-old" never enter "reports".
fn skill_files<'a>(
    files: &'a BTreeMap<String, CatalogFile>,
    skill_md_uri: &'a str,
) -> impl Iterator<Item = &'a CatalogFile> {
    let prefix = skill_md_uri
        .strip_suffix("SKILL.md")
        .unwrap_or(skill_md_uri);
    files
        .range::<str, _>((
            std::ops::Bound::Excluded(prefix),
            std::ops::Bound::Unbounded,
        ))
        .take_while(move |(uri, _)| uri.starts_with(prefix))
        .map(|(_, file)| file)
}

fn build_manifest(files: &BTreeMap<String, CatalogFile>, uri: &str) -> Vec<SkillResource> {
    skill_files(files, uri)
        .map(|file| SkillResource {
            uri: file.uri.clone(),
            digest: file.digest(),
            size: file.bytes.len() as u64,
        })
        .collect()
}

fn walk(
    dir: &DirHandle,
    prefix: &str,
    policy: &DirectoryPolicy,
    depth: usize,
    files: &mut BTreeSet<String>,
    dirs: &mut BTreeSet<String>,
) -> Result<(), CatalogError> {
    let DirectoryOptions {
        max_files,
        max_depth,
        max_directories,
        ..
    } = policy.options;
    let include_hidden = policy.include_hidden;
    if depth > max_depth {
        return Err(CatalogError::Limit {
            limit: max_depth,
            what: "directory depth",
        });
    }
    for (name, kind) in dir.read_entries(include_hidden)? {
        let relative = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        match kind {
            EntryKind::Dir => {
                if dirs.len() >= max_directories {
                    return Err(CatalogError::Limit {
                        limit: max_directories,
                        what: "directories",
                    });
                }
                let Some(sub) = dir.open_subdir(&name)? else {
                    continue;
                };
                dirs.insert(relative.clone());
                walk(&sub, &relative, policy, depth + 1, files, dirs)?;
            }
            EntryKind::File => {
                if files.len() >= max_files {
                    return Err(CatalogError::Limit {
                        limit: max_files,
                        what: "files",
                    });
                }
                files.insert(relative);
            }
        }
    }
    Ok(())
}

fn outer_skill<'a>(
    path: &'a str,
    budgets: &BTreeMap<&str, (String, SkillLimits)>,
) -> Option<&'a str> {
    std::iter::once("")
        .chain(path.match_indices('/').map(|(i, _)| &path[..=i]))
        .find(|prefix| budgets.contains_key(prefix))
}

fn read_file(
    root: &DirHandle,
    relative: &str,
    options: &DirectoryOptions,
    remaining: &mut u64,
    skill: Option<&mut (String, SkillLimits)>,
) -> Result<Option<Vec<u8>>, CatalogError> {
    let mut limit = *remaining;
    if let Some((uri, left)) = skill.as_deref() {
        if left.max_files == 0 {
            return Err(CatalogError::SkillLimit {
                skill: uri.clone(),
                what: "files",
                limit: options.skill_limits.max_files as u64,
            });
        }
        limit = limit.min(left.max_bytes);
    }
    let Some(file) = root.open_relative_file(relative)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    // Metadata lets us reject large sparse files immediately. The bounded
    // read is authoritative even if the file has grown since metadata().
    if file.metadata()?.len() <= limit {
        file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
        if bytes.len() as u64 <= limit {
            *remaining -= bytes.len() as u64;
            if let Some((_, left)) = skill {
                left.max_bytes -= bytes.len() as u64;
                left.max_files -= 1;
            }
            return Ok(Some(bytes));
        }
    }
    if let Some((uri, left)) = skill
        && left.max_bytes <= *remaining
    {
        return Err(CatalogError::SkillLimit {
            skill: uri.clone(),
            what: "bytes",
            limit: options.skill_limits.max_bytes,
        });
    }
    Err(CatalogError::Limit {
        limit: usize::try_from(options.max_bytes).unwrap_or(usize::MAX),
        what: "bytes",
    })
}
