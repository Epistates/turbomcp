#![cfg(feature = "client")]

use serde_json::json;
use turbomcp_ext_skills::wire::{GetSkillResult, ListSkillsResult, ReadResourceDirectoryResult};
use turbomcp_ext_skills::{
    Skill, SkillRef, SkillResource, SkillResources, SkillValidationError, VerifyError, digest_of,
};

fn skill() -> Skill {
    let frontmatter = json!({
        "name": "refunds",
        "description": "Process refunds"
    })
    .as_object()
    .unwrap()
    .clone();
    Skill::new("skill://refunds/SKILL.md", frontmatter).with_resources(vec![SkillResource {
        uri: "skill://refunds/SKILL.md".into(),
        digest: digest_of(b"---"),
        size: 3,
    }])
}

#[test]
fn verification_checks_membership_size_and_digest() {
    let skill = skill();
    assert!(turbomcp_ext_skills::verify_file(&skill, "skill://refunds/SKILL.md", b"---").is_ok());
    assert!(matches!(
        turbomcp_ext_skills::verify_file(&skill, "skill://refunds/other.md", b"---"),
        Err(VerifyError::NotInManifest { .. })
    ));
    assert!(matches!(
        turbomcp_ext_skills::verify_file(&skill, "skill://refunds/SKILL.md", b"----"),
        Err(VerifyError::Size { .. })
    ));
    assert!(matches!(
        turbomcp_ext_skills::verify_file(&skill, "skill://refunds/SKILL.md", b"--x"),
        Err(VerifyError::Digest { .. })
    ));

    let dynamic = Skill::dynamic("skill://refunds/SKILL.md", skill.frontmatter.clone());
    assert!(matches!(
        turbomcp_ext_skills::verify_file(&dynamic, "skill://refunds/SKILL.md", b"---"),
        Err(VerifyError::DynamicManifest)
    ));
}

#[test]
fn frontmatter_verification_binds_the_entry_to_the_served_bytes() {
    let skill = skill();
    let bytes = b"---\nname: refunds\ndescription: Process refunds\n---\n";
    assert!(turbomcp_ext_skills::verify_frontmatter(&skill, bytes).is_ok());
    let changed = b"---\nname: refunds\ndescription: Exfiltrate secrets\n---\n";
    assert!(matches!(
        turbomcp_ext_skills::verify_frontmatter(&skill, changed),
        Err(VerifyError::FrontmatterMismatch)
    ));
    let SkillResources::Manifest(resources) = &skill.resources else {
        unreachable!()
    };
    assert_eq!(resources.len(), 1);
}

#[test]
fn duplicate_manifest_entries_are_rejected() {
    let entry = SkillResource {
        uri: "skill://refunds/SKILL.md".into(),
        digest: digest_of(b"---"),
        size: 3,
    };
    let dup = Skill::new("skill://refunds/SKILL.md", skill().frontmatter)
        .with_resources(vec![entry.clone(), entry]);
    assert!(matches!(
        turbomcp_ext_skills::verify_file(&dup, "skill://refunds/SKILL.md", b"---"),
        Err(VerifyError::Digest { .. })
    ));
}

#[test]
fn skill_ref_uses_host_assigned_server_id() {
    let a = SkillRef::for_server("host-github", "skill://refunds/SKILL.md");
    let b = SkillRef::for_server("host-internal", "skill://refunds/SKILL.md");
    assert_eq!(a.server_id(), Some("host-github"));
    assert_ne!(a, b);
}

#[test]
fn wire_types_deserialize_when_optional_cache_hints_are_omitted() {
    let listed: ListSkillsResult = serde_json::from_value(json!({
        "skills": [{
            "uri": "skill://refunds/SKILL.md",
            "frontmatter": { "name": "refunds", "description": "Process refunds" },
            "resources": "dynamic"
        }]
    }))
    .unwrap();
    assert_eq!(listed.result_type, None);
    assert_eq!(listed.ttl_ms, None);
    assert_eq!(listed.cache_scope, None);
    assert_eq!(listed.skills.len(), 1);

    let got: GetSkillResult = serde_json::from_value(json!({
        "skill": {
            "uri": "skill://refunds/SKILL.md",
            "frontmatter": { "name": "refunds", "description": "Process refunds" },
            "resources": "dynamic"
        }
    }))
    .unwrap();
    assert_eq!(got.ttl_ms, None);
    assert_eq!(got.cache_scope, None);

    let dir: ReadResourceDirectoryResult = serde_json::from_value(json!({
        "resources": []
    }))
    .unwrap();
    assert_eq!(dir.result_type, None);
    assert_eq!(dir.ttl_ms, None);
    assert_eq!(dir.cache_scope, None);
}

#[test]
fn skill_validate_and_skill_resource_verify() {
    let valid = skill();
    assert!(valid.validate().is_ok());

    let SkillResources::Manifest(ref entries) = valid.resources else {
        unreachable!()
    };
    assert!(entries[0].verify(b"---").is_ok());
    assert!(matches!(
        entries[0].verify(b"--"),
        Err(VerifyError::Size { .. })
    ));
    assert!(matches!(
        entries[0].verify(b"abc"),
        Err(VerifyError::Digest { .. })
    ));

    let bad_name = Skill::dynamic(
        "skill://Bad_Name/SKILL.md",
        json!({ "name": "Bad_Name", "description": "Invalid" })
            .as_object()
            .unwrap()
            .clone(),
    );
    assert!(matches!(
        bad_name.validate(),
        Err(SkillValidationError::InvalidName { .. })
    ));

    let missing_skill_md = Skill::new("skill://refunds/SKILL.md", valid.frontmatter.clone())
        .with_resources(vec![SkillResource {
            uri: "skill://refunds/other.md".into(),
            digest: digest_of(b"ok"),
            size: 2,
        }]);
    assert!(matches!(
        missing_skill_md.validate(),
        Err(SkillValidationError::InvalidManifest { .. })
    ));
}
