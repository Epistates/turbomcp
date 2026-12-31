use std::fs;

use turbomcp_ext_skills::{
    CatalogError, Skill, SkillCatalog, SkillLimits, SkillResource, SkillResources, digest_of,
};

fn write(path: &std::path::Path, contents: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

#[test]
fn indexes_a_directory_of_skills_with_exact_manifests() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let skill_md =
        b"---\nname: refunds\ndescription: Process refunds\nlicense: Apache-2.0\n---\n# Refunds\n";
    write(&root.join("acme/billing/refunds/SKILL.md"), skill_md);
    write(
        &root.join("acme/billing/refunds/examples/email.md"),
        b"Subject: refund\n",
    );
    write(
        &root.join("acme/billing/refunds/assets/logo.bin"),
        &[0, 159, 146, 150],
    );

    let catalog = SkillCatalog::from_dir(root).unwrap();
    let skill = catalog
        .get("skill://acme/billing/refunds/SKILL.md")
        .expect("skill");
    assert_eq!(skill.name(), Some("refunds"));
    assert_eq!(skill.frontmatter["license"], "Apache-2.0");
    let SkillResources::Manifest(manifest) = &skill.resources else {
        panic!("expected a manifest");
    };
    assert_eq!(manifest.len(), 3);
    let skill_entry = manifest
        .iter()
        .find(|entry| entry.uri.ends_with("/SKILL.md"))
        .unwrap();
    assert_eq!(skill_entry.digest, digest_of(skill_md));
    assert_eq!(skill_entry.size, skill_md.len() as u64);

    let binary = catalog
        .file("skill://acme/billing/refunds/assets/logo.bin")
        .unwrap();
    assert_eq!(binary.bytes, vec![0, 159, 146, 150]);
    assert_eq!(binary.mime_type, "application/octet-stream");
}

#[test]
fn directory_reads_are_direct_children_only() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        &root.join("refunds/SKILL.md"),
        b"---\nname: refunds\ndescription: Process refunds\n---\n",
    );
    write(&root.join("refunds/templates/invoice.md"), b"invoice");
    write(&root.join("refunds/templates/regional/eu.md"), b"eu");

    let catalog = SkillCatalog::from_dir(root).unwrap();
    let children = catalog
        .read_directory("skill://refunds/templates")
        .expect("directory");
    let uris: Vec<_> = children.iter().map(|entry| entry.uri.as_str()).collect();
    assert_eq!(
        uris,
        vec![
            "skill://refunds/templates/invoice.md",
            "skill://refunds/templates/regional",
        ]
    );
    assert_eq!(children[1].mime_type, "inode/directory");
    assert!(catalog.read_directory("skill://refunds/SKILL.md").is_none());
    assert!(catalog.read_directory("skill://missing").is_none());
}

#[test]
fn in_code_catalog_can_be_dynamic() {
    let skill = Skill::dynamic(
        "skill://reports/daily/SKILL.md",
        serde_json::json!({
            "name": "daily",
            "description": "Assemble today's report"
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    let catalog = SkillCatalog::builder()
        .skill(skill)
        .file(
            "skill://reports/daily/SKILL.md",
            b"---\nname: daily\ndescription: Assemble today's report\n---\n".to_vec(),
        )
        .build()
        .unwrap();
    assert_eq!(
        catalog
            .get("skill://reports/daily/SKILL.md")
            .unwrap()
            .resources,
        SkillResources::Dynamic
    );
}

#[test]
fn invalid_name_and_missing_files_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    write(
        &dir.path().join("refunds/SKILL.md"),
        b"---\nname: other\ndescription: Process refunds\n---\n",
    );
    assert!(matches!(
        SkillCatalog::from_dir(dir.path()),
        Err(CatalogError::NameMismatch { .. })
    ));

    let skill = Skill::from_skill_md(
        "skill://refunds/SKILL.md",
        b"---\nname: refunds\ndescription: Process refunds\n---\n",
    )
    .unwrap()
    .with_resources(vec![turbomcp_ext_skills::SkillResource {
        uri: "skill://refunds/missing.md".into(),
        digest: "sha256:00".into(),
        size: 1,
    }]);
    assert!(matches!(
        SkillCatalog::builder()
            .skill(skill)
            .file(
                "skill://refunds/SKILL.md",
                b"---\nname: refunds\ndescription: Process refunds\n---\n".to_vec()
            )
            .build(),
        Err(CatalogError::MissingFile { .. })
    ));
}

fn skill_md(name: &str, description: &str) -> Vec<u8> {
    format!("---\nname: {name}\ndescription: {description}\n---\n# {name}\n").into_bytes()
}

#[test]
fn an_in_code_entry_must_match_its_uri_and_served_frontmatter() {
    let frontmatter = serde_json::json!({
        "name": "refunds",
        "description": "Process refunds"
    })
    .as_object()
    .unwrap()
    .clone();
    let wrong_uri = Skill::new("skill://other/SKILL.md", frontmatter.clone());
    assert!(matches!(
        SkillCatalog::builder()
            .skill(wrong_uri)
            .file(
                "skill://other/SKILL.md",
                skill_md("refunds", "Process refunds")
            )
            .build(),
        Err(CatalogError::NameMismatch { .. })
    ));

    let entry = Skill::new("skill://refunds/SKILL.md", frontmatter);
    assert!(matches!(
        SkillCatalog::builder()
            .skill(entry)
            .file(
                "skill://refunds/SKILL.md",
                b"---\nname: refunds\ndescription: Something else\n---\n".to_vec(),
            )
            .build(),
        Err(CatalogError::FrontmatterMismatch(_))
    ));
}

#[test]
fn a_manifest_must_be_complete_and_match_the_served_bytes() {
    let frontmatter = serde_json::json!({
        "name": "refunds",
        "description": "Process refunds"
    })
    .as_object()
    .unwrap()
    .clone();
    let skill_md = skill_md("refunds", "Process refunds");
    let entry =
        Skill::new("skill://refunds/SKILL.md", frontmatter).with_resources(vec![SkillResource {
            uri: "skill://refunds/SKILL.md".into(),
            digest: digest_of(&skill_md),
            size: skill_md.len() as u64,
        }]);
    let missing = SkillCatalog::builder()
        .skill(entry.clone())
        .file("skill://refunds/SKILL.md", skill_md.clone())
        .file("skill://refunds/extra.md", b"extra".to_vec())
        .build();
    assert!(matches!(
        missing,
        Err(CatalogError::IncompleteManifest { .. })
    ));

    let mut wrong = entry;
    let SkillResources::Manifest(resources) = &mut wrong.resources else {
        unreachable!()
    };
    resources[0].size += 1;
    assert!(matches!(
        SkillCatalog::builder()
            .skill(wrong)
            .file("skill://refunds/SKILL.md", skill_md)
            .build(),
        Err(CatalogError::IncompleteManifest { .. })
    ));
}

#[test]
fn per_skill_limits_are_enforced_and_overridable() {
    let frontmatter = serde_json::json!({
        "name": "refunds",
        "description": "Process refunds"
    })
    .as_object()
    .unwrap()
    .clone();
    let skill_md = skill_md("refunds", "Process refunds");
    let builder = SkillCatalog::builder()
        .skill(Skill::new("skill://refunds/SKILL.md", frontmatter))
        .file("skill://refunds/SKILL.md", skill_md.clone())
        .file("skill://refunds/extra.md", vec![b'x'; 128]);
    assert!(matches!(
        builder.with_skill_limits(SkillLimits::new(2, 16)).build(),
        Err(CatalogError::SkillLimit { .. })
    ));

    let catalog = SkillCatalog::builder()
        .skill(Skill::new(
            "skill://refunds/SKILL.md",
            serde_json::json!({
                "name": "refunds",
                "description": "Process refunds"
            })
            .as_object()
            .unwrap()
            .clone(),
        ))
        .file("skill://refunds/SKILL.md", skill_md)
        .file("skill://refunds/extra.md", vec![b'x'; 128])
        .with_skill_limits(SkillLimits::unlimited())
        .build()
        .unwrap();
    assert_eq!(catalog.skills().len(), 1);
}

#[test]
fn dynamic_limits_include_nested_files_but_exclude_sibling_prefixes() {
    let uri = "skill://reports/SKILL.md";
    let md = skill_md("reports", "Generate reports");
    let bytes = md.len() as u64 + 1;
    let build = |limits| {
        let entry = Skill::from_skill_md(uri, &md).unwrap();
        SkillCatalog::builder()
            .skill(Skill::dynamic(uri, entry.frontmatter))
            .file(uri, md.clone())
            .file("skill://reports/parts/a.txt", vec![1])
            .file("skill://reports-old/a.txt", vec![2])
            .file("skill://reports2/a.txt", vec![3])
            .with_skill_limits(limits)
            .build()
    };
    build(SkillLimits::new(2, bytes)).unwrap();
    assert!(matches!(
        build(SkillLimits::new(1, bytes)),
        Err(CatalogError::SkillLimit { what: "files", .. })
    ));
    assert!(matches!(
        build(SkillLimits::new(2, bytes - 1)),
        Err(CatalogError::SkillLimit { what: "bytes", .. })
    ));
}

#[test]
fn publication_requires_a_marker_and_global_budget_counts_extras() {
    use turbomcp_ext_skills::DirectoryOptions;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let md = skill_md("reports", "Reports");
    write(&root.join("reports/SKILL.md"), &md);
    write(&root.join("reports-old/private.txt"), b"old");
    let mut options = DirectoryOptions {
        max_bytes: md.len() as u64,
        ..DirectoryOptions::default()
    };
    let load = |opts| SkillCatalog::from_dir_with_options(root, opts);
    let catalog = load(options).unwrap();
    assert!(!catalog.contains_file("skill://reports-old/private.txt"));
    assert!(!catalog.contains_directory("skill://reports-old"));
    options.include_unlisted = true;
    assert!(matches!(
        load(options),
        Err(CatalogError::Limit { what: "bytes", .. })
    ));
    options.max_bytes += 3;
    assert!(
        load(options)
            .unwrap()
            .contains_file("skill://reports-old/private.txt")
    );
    options.max_directories = 1;
    assert!(matches!(
        load(options),
        Err(CatalogError::Limit {
            what: "directories",
            ..
        })
    ));
}

#[test]
fn directory_walk_enforces_byte_limit_before_building_skill() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        &root.join("big/SKILL.md"),
        b"---\nname: big\ndescription: Oversized skill\n---\n",
    );
    write(&root.join("big/blob.bin"), &vec![0u8; 256]);
    assert!(matches!(
        SkillCatalog::from_dir_with_limits(root, 100, 16, SkillLimits::new(10, 64)),
        Err(CatalogError::SkillLimit { what: "bytes", .. })
    ));
}

#[test]
fn nested_files_count_once_globally_and_against_the_parent() {
    use turbomcp_ext_skills::DirectoryOptions;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("reports");
    let parent = skill_md("reports", "Reports");
    let nested = skill_md("sales", "Sales");
    write(&root.join("SKILL.md"), &parent);
    write(&root.join("nested/sales/SKILL.md"), &nested);
    let n = (parent.len() + nested.len()) as u64;
    let mut opts = DirectoryOptions {
        max_bytes: n,
        skill_limits: SkillLimits::new(2, n),
        ..Default::default()
    };
    let catalog = SkillCatalog::from_dir_with_options(&root, opts).unwrap();
    assert_eq!(catalog.skills().len(), 2);
    assert!(catalog.contains_file("skill://reports/nested/sales/SKILL.md"));
    opts.skill_limits.max_bytes -= 1;
    assert!(matches!(
        SkillCatalog::from_dir_with_options(&root, opts),
        Err(CatalogError::SkillLimit { what: "bytes", .. })
    ));
    opts.skill_limits = SkillLimits::new(1, n);
    assert!(matches!(
        SkillCatalog::from_dir_with_options(&root, opts),
        Err(CatalogError::SkillLimit { what: "files", .. })
    ));
}

#[test]
fn sparse_files_are_skipped_outside_skills_and_bounded_inside_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("large.bin");
    fs::File::create(&path).unwrap().set_len(1 << 30).unwrap();
    assert!(
        SkillCatalog::from_dir(dir.path())
            .unwrap()
            .skills()
            .is_empty()
    );
    write(&dir.path().join("SKILL.md"), &skill_md("unused", "Test"));
    assert!(matches!(
        SkillCatalog::from_dir(dir.path()),
        Err(CatalogError::SkillLimit { what: "bytes", .. })
    ));
}

#[test]
fn builder_rejects_dot_segment_and_control_char_uris() {
    let frontmatter = serde_json::json!({
        "name": "refunds",
        "description": "Process refunds"
    })
    .as_object()
    .unwrap()
    .clone();
    for bad in [
        "skill://refunds/../escape.md",
        "skill://refunds/./file.md",
        "skill://refunds/bad name.md",
        "skill://refunds/bad\nname.md",
    ] {
        let res = SkillCatalog::builder()
            .skill(Skill::new("skill://refunds/SKILL.md", frontmatter.clone()))
            .file(
                "skill://refunds/SKILL.md",
                skill_md("refunds", "Process refunds"),
            )
            .file(bad, b"x".to_vec())
            .build();
        assert!(
            matches!(res, Err(CatalogError::SkillUri(_))),
            "expected SkillUri error for {bad:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn symlinked_marker_does_not_publish_siblings() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("other"), b"private");
    std::os::unix::fs::symlink("other", root.join("SKILL.md")).unwrap();
    let catalog = SkillCatalog::from_dir(root).unwrap();
    assert!(catalog.skills().is_empty());
    assert!(!catalog.contains_file("skill://other"));
}

#[cfg(unix)]
#[test]
fn symlinked_root_skill_md_does_not_flip_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("SKILL.md");
    fs::write(
        &target,
        b"---\nname: outside\ndescription: Outside file\n---\n",
    )
    .unwrap();
    let root = dir.path().join("skills-root");
    write(
        &root.join("refunds/SKILL.md"),
        b"---\nname: refunds\ndescription: Process refunds\n---\n",
    );
    std::os::unix::fs::symlink(&target, root.join("SKILL.md")).unwrap();

    let catalog = SkillCatalog::from_dir(&root).unwrap();
    assert!(catalog.get("skill://refunds/SKILL.md").is_some());
    assert!(catalog.get("skill://skills-root/SKILL.md").is_none());
}

#[test]
fn dotfiles_are_excluded_by_default_and_opt_in_via_options() {
    use turbomcp_ext_skills::DirectoryPolicy;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        &root.join("refunds/SKILL.md"),
        &skill_md("refunds", "Process refunds"),
    );
    write(&root.join("refunds/.env"), b"API_KEY=super-secret\n");
    write(
        &root.join("refunds/.npmrc"),
        b"//registry/:_authToken=tok\n",
    );
    write(&root.join("refunds/.git/config"), b"[core]\n");
    write(&root.join("refunds/visible.md"), b"public docs\n");

    let default_catalog = SkillCatalog::from_dir(root).unwrap();
    assert!(default_catalog.contains_file("skill://refunds/visible.md"));
    assert!(!default_catalog.contains_file("skill://refunds/.env"));
    assert!(!default_catalog.contains_file("skill://refunds/.npmrc"));
    assert!(!default_catalog.contains_file("skill://refunds/.git/config"));
    assert!(!default_catalog.contains_directory("skill://refunds/.git"));

    let with_hidden = SkillCatalog::from_dir_with_policy(
        root,
        DirectoryPolicy::default().with_include_hidden(true),
    )
    .unwrap();
    assert!(with_hidden.contains_file("skill://refunds/.env"));
    assert!(with_hidden.contains_file("skill://refunds/.npmrc"));
    assert!(with_hidden.contains_file("skill://refunds/.git/config"));
}

#[cfg(unix)]
#[test]
fn symlinked_subdirectories_files_and_fifos_are_skipped_without_hanging() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    write(&outside.path().join("secret.txt"), b"top-secret");

    let root = dir.path();
    write(
        &root.join("refunds/SKILL.md"),
        &skill_md("refunds", "Process refunds"),
    );
    // Symlinked file and symlinked subdirectory pointing outside `root`.
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        root.join("refunds/leaked.txt"),
    )
    .unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("refunds/escape-dir")).unwrap();

    // Named pipe (FIFO) inside the skill directory must not block `from_dir`.
    let fifo_path = root.join("refunds/hang.fifo");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo_path)
        .status()
        .expect("mkfifo available on Unix");
    assert!(status.success(), "mkfifo failed");

    let catalog = SkillCatalog::from_dir(root).unwrap();
    assert!(catalog.contains_file("skill://refunds/SKILL.md"));
    assert!(!catalog.contains_file("skill://refunds/leaked.txt"));
    assert!(!catalog.contains_file("skill://refunds/escape-dir/secret.txt"));
    assert!(!catalog.contains_file("skill://refunds/hang.fifo"));
}

#[test]
fn from_dir_percent_encodes_spaces_and_special_chars_and_builder_rejects_encoded_dots() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        &root.join("refunds/SKILL.md"),
        &skill_md("refunds", "Process refunds"),
    );
    write(&root.join("refunds/my guide.md"), b"guide body");
    write(&root.join("refunds/100% done#1.md"), b"percent body");
    #[cfg(unix)]
    write(&root.join("refunds/query?.md"), b"query body");
    write(
        &root.join("caf\u{00e9}/SKILL.md"),
        &skill_md("caf\u{00e9}", "Unicode skill name"),
    );

    let catalog = SkillCatalog::from_dir(root).unwrap();
    assert_eq!(
        catalog.file("skill://refunds/my%20guide.md").unwrap().bytes,
        b"guide body"
    );
    assert_eq!(
        catalog
            .file("skill://refunds/100%25%20done%231.md")
            .unwrap()
            .bytes,
        b"percent body"
    );
    #[cfg(unix)]
    assert_eq!(
        catalog.file("skill://refunds/query%3F.md").unwrap().bytes,
        b"query body"
    );
    assert!(
        catalog
            .get("skill://caf%C3%A9/SKILL.md")
            .is_some_and(|s| s.name() == Some("caf\u{00e9}"))
    );

    let frontmatter = serde_json::json!({
        "name": "refunds",
        "description": "Process refunds"
    })
    .as_object()
    .unwrap()
    .clone();
    for bad in [
        "skill://refunds/%2e%2e/escape.md",
        "skill://refunds/%2E%2E/escape.md",
        "skill://refunds/%2e/current.md",
        "skill://refunds/a%2fb.md",
        "skill://refunds/a%5cb.md",
        "skill://refunds/a%00b.md",
        "skill://refunds/bad%ZZ.md",
    ] {
        let res = SkillCatalog::builder()
            .skill(Skill::new("skill://refunds/SKILL.md", frontmatter.clone()))
            .file(
                "skill://refunds/SKILL.md",
                skill_md("refunds", "Process refunds"),
            )
            .file(bad, b"x".to_vec())
            .build();
        assert!(
            matches!(res, Err(CatalogError::SkillUri(_))),
            "expected SkillUri rejection for {bad:?}"
        );
    }
}

#[test]
fn agent_skills_name_validation_and_frontmatter_edge_cases() {
    use turbomcp_ext_skills::is_valid_skill_name;

    for good in ["a", "refunds", "refunds-v2", "caf\u{00e9}", &"a".repeat(64)] {
        assert!(is_valid_skill_name(good), "expected valid name {good:?}");
    }
    for bad in [
        "",
        "MySkill",
        "-leading",
        "trailing-",
        "double--hyphen",
        "has space",
        "has_underscore",
        "has.dot",
        "Caf\u{00e9}",
        &"a".repeat(65),
    ] {
        assert!(!is_valid_skill_name(bad), "expected invalid name {bad:?}");
    }

    // Trailing spaces on `---` delimiters are accepted.
    let trailing_spaces = b"---   \nname: refunds\ndescription: Process refunds\n---  \n# Body\n";
    let parsed = Skill::from_skill_md("skill://refunds/SKILL.md", trailing_spaces).unwrap();
    assert_eq!(parsed.name(), Some("refunds"));

    // Whitespace-only name or description is rejected.
    assert!(
        Skill::from_skill_md(
            "skill://refunds/SKILL.md",
            b"---\nname: \"   \"\ndescription: ok\n---\n"
        )
        .is_err()
    );
    assert!(
        Skill::from_skill_md(
            "skill://refunds/SKILL.md",
            b"---\nname: refunds\ndescription: \"  \\t \"\n---\n"
        )
        .is_err()
    );

    // Invalid Agent Skills name fails catalog loading.
    let dir = tempfile::tempdir().unwrap();
    write(
        &dir.path().join("Bad_Name/SKILL.md"),
        &skill_md("Bad_Name", "Invalid name"),
    );
    assert!(matches!(
        SkillCatalog::from_dir(dir.path()),
        Err(CatalogError::InvalidSkillName { .. })
    ));
}

#[test]
fn atomic_reload_updates_shared_handles_and_preserves_snapshot_on_error() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        &root.join("refunds/SKILL.md"),
        &skill_md("refunds", "Process refunds v1"),
    );

    let catalog = SkillCatalog::from_dir(root).unwrap();
    let handle = catalog.clone();

    assert!(
        !catalog.reload().unwrap(),
        "unchanged directory returns false"
    );
    let listed = catalog.listed_resources();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].uri, "skill://refunds/SKILL.md");
    assert_eq!(listed[0].name, "refunds");
    assert_eq!(listed[0].description.as_deref(), Some("Process refunds v1"));

    // Modify disk contents and reload.
    write(
        &root.join("refunds/SKILL.md"),
        &skill_md("refunds", "Process refunds v2"),
    );
    write(&root.join("refunds/extra.md"), b"extra");
    assert!(catalog.reload().unwrap(), "changed directory returns true");
    assert_eq!(
        handle
            .get("skill://refunds/SKILL.md")
            .unwrap()
            .description(),
        Some("Process refunds v2")
    );
    assert!(handle.contains_file("skill://refunds/extra.md"));

    // Introduce invalid SKILL.md: reload errors, previous snapshot remains active.
    write(&root.join("refunds/SKILL.md"), b"not frontmatter");
    assert!(catalog.reload().is_err());
    assert_eq!(
        handle
            .get("skill://refunds/SKILL.md")
            .unwrap()
            .description(),
        Some("Process refunds v2")
    );

    // In-memory builder catalog reload is a no-op returning Ok(false).
    let in_memory = SkillCatalog::builder().build().unwrap();
    assert!(!in_memory.reload().unwrap());
}
