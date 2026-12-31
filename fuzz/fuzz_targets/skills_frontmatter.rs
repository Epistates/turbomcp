#![no_main]
//! SEP-2640 Skills untrusted parser surface: `SKILL.md` YAML frontmatter
//! parsing, Agent Skills naming rules, URI path-traversal & percent-decoding
//! safety, wire `Skill` validation, and in-memory `SkillCatalog` assembly.
//! None may panic on arbitrary peer input.

use libfuzzer_sys::fuzz_target;
use turbomcp_ext_skills::{Skill, SkillCatalog, is_valid_skill_name};

fuzz_target!(|input: (String, Vec<u8>, Vec<u8>)| {
    let (uri_or_name, skill_md_bytes, wire_json) = input;

    let _ = is_valid_skill_name(&uri_or_name);

    // Parse raw SKILL.md YAML frontmatter and exercise validation + catalog build.
    if let Ok(skill) = Skill::from_skill_md(uri_or_name.clone(), &skill_md_bytes) {
        let _ = skill.validate();
        let _ = SkillCatalog::builder()
            .file(uri_or_name.clone(), skill_md_bytes.clone())
            .skill(skill)
            .build();
    }

    // Also try with a well-formed `skill://<name>/SKILL.md` URI so the fuzzer
    // reaches deep frontmatter + manifest validation paths quickly.
    let synthetic_uri = format!("skill://{uri_or_name}/SKILL.md");
    if let Ok(skill) = Skill::from_skill_md(synthetic_uri.clone(), &skill_md_bytes) {
        let _ = skill.validate();
        let _ = SkillCatalog::builder()
            .file(synthetic_uri, skill_md_bytes)
            .skill(skill)
            .build();
    }

    // Wire JSON decoding + structural & URI-traversal validation.
    if let Ok(wire_skill) = serde_json::from_slice::<Skill>(&wire_json) {
        let _ = wire_skill.validate();
    }
});
