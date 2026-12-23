# turbomcp-ext-skills

Agent Skills (`io.modelcontextprotocol/skills`) support for TurboMCP v4,
defined against the `2026-07-28` protocol revision.

Servers publish skills as ordinary MCP resources. The extension adds
`skills/list`, `skills/get`, and optional `resources/directory/read`; file
bytes always flow through `resources/read`. Each catalog entry carries the
verbatim frontmatter and either a complete SHA-256 manifest or an explicit
`"dynamic"` marker.

## Features

- `server` (default): `SkillsExtension` and bounded directory/in-code catalogs.
- `client`: capability declaration plus typed discovery and verification
  helpers.

## Server

```rust,ignore
use std::sync::Arc;
use turbomcp_ext_skills::{SkillCatalog, SkillsExtension};

let catalog = SkillCatalog::from_dir("./skills")?;
let extension = SkillsExtension::new(catalog)
    .with_directory_read(true) // optional; advertised as directoryRead
    .with_page_size(50);

let server = my_server
    .into_server()
    .with_extension(Arc::new(extension))
    .build();
```

Use a trusted, stable publication tree. A regular `SKILL.md` publishes **all
regular files in its directory and descendants**, including hidden files.
A marker at the root publishes the whole tree. The walk skips symlinks and
special files. Every nested skill remains independently discoverable and
belongs to its parent manifest. Reads use the in-memory snapshot.

**Migrating from RC.2** — Files outside all skills are no longer read or
served by default. To keep intentionally public extras in a dedicated
publication tree, opt in explicitly.

```rust
use turbomcp_ext_skills::{DirectoryOptions, SkillCatalog};

let catalog = SkillCatalog::from_dir_with_options("./public", DirectoryOptions {
    include_unlisted: true,
    max_bytes: 32 * 1024 * 1024,
    ..DirectoryOptions::default()
})?;
```

Default traversal limits are 10,000 regular files, 10,000 subdirectories and
depth 64. Each skill can contain 512 files and 16 MiB, including descendants.
The entire snapshot can read 64 MiB of file content, counting nested files
once. These are raw byte limits, excluding indexes and parsed metadata.
`SkillLimits::unlimited()` disables only the per-skill bounds. Keep the tree
unchanged during indexing and rebuild the snapshot to publish updates.

In-code catalogs use the same resolver:

```rust,ignore
use turbomcp_ext_skills::{Skill, SkillCatalog};

let catalog = SkillCatalog::builder()
    .skill(Skill::dynamic(uri.clone(), frontmatter))
    .file(uri, skill_md_bytes)
    .file("skill://greeter/examples/friendly.txt", bytes)
    .build()?;
```

`Skill::dynamic` is for content whose supporting files cannot carry stable
digests. `SKILL.md` remains required and its frontmatter is verified against
the entry. A normal `Skill::new` gets a complete manifest automatically from
the files registered under its URI.

## Client

```rust,ignore
use turbomcp_ext_skills::{declare, get_skill, list_skills, read_skill_file, verify_file};

let builder = declare(ClientBuilder::new("skills-host", "1.0"), true);
let client = connect(builder).await?;

let page = list_skills(&client, None).await?;
let entry = get_skill(&client, &page.skills[0].uri).await?.skill;
let contents = read_skill_file(&client, &entry.uri).await?;
// Extract the exact text/blob bytes, then verify before activation:
verify_file(&entry, &entry.uri, skill_md_bytes)?;
```

`verify_file` checks manifest membership, exact byte length, and SHA-256.
`verify_frontmatter` checks that the retrieved `SKILL.md` frontmatter matches
the entry. Dynamic entries return `VerifyError::DynamicManifest` rather than
silently skipping verification.

Activation, user approval, `allowed-tools`, cross-server reads, nested skills,
and model-context insertion are host security decisions. This crate provides
the wire and integrity primitives; it does not activate a skill automatically.
