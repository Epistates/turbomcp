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

A directory root with its own `SKILL.md` is one skill. Otherwise each
subdirectory is indexed independently and nested `SKILL.md` files become flat
skill entries. Symlinks and special files are skipped, and reads never join a
client-provided URI onto the filesystem.

The default catalog bounds are 10,000 files, depth 64, 512 files per skill,
and 16 MiB per skill. Use `from_dir_bounded` / `from_dir_with_limits` to tune
them, or `SkillLimits::unlimited()` as an explicit per-skill escape hatch.
Catalogs are snapshots: rebuild and re-register the extension to publish
changes.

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
