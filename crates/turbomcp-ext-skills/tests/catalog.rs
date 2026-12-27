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
