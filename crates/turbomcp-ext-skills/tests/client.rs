#![cfg(feature = "client")]

use serde_json::json;
use turbomcp_ext_skills::{Skill, SkillResource, SkillResources, VerifyError, digest_of};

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
