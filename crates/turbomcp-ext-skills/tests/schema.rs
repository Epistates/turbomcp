//! Conformance to the extension's published JSON Schema.
//!
//! The schema and the specification's message-flow examples are vendored
//! together (see `fixtures/README.md`). These tests validate both: the
//! upstream examples still validate, and the values this crate emits are
//! valid instances of the extension's own types.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use turbomcp_ext_skills::{EXTENSION_ID, RESOURCES_DIRECTORY_READ, SKILLS_GET, SKILLS_LIST, Skill};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn schema() -> Value {
    serde_json::from_str(&std::fs::read_to_string(fixtures().join("schema.json")).unwrap()).unwrap()
}

fn validator(name: &str) -> jsonschema::Validator {
    let mut root = schema();
    root["$ref"] = Value::String(format!("#/$defs/{name}"));
    jsonschema::validator_for(&root).unwrap()
}

fn assert_valid(name: &str, value: &Value) {
    let validator = validator(name);
    let errors: Vec<_> = validator
        .iter_errors(value)
        .map(|error| error.to_string())
        .collect();
    assert!(errors.is_empty(), "{name} rejected {value}: {errors:#?}");
}

fn stem(method: &str) -> &'static str {
    match method {
        SKILLS_LIST => "ListSkills",
        SKILLS_GET => "GetSkill",
        RESOURCES_DIRECTORY_READ => "ReadResourceDirectory",
        "resources/read" => "ReadResource",
        other => panic!("example method {other} has no schema mapping"),
    }
}

#[test]
fn every_published_message_flow_example_validates() {
    let mut requests = HashMap::new();
    let mut files: Vec<_> = std::fs::read_dir(fixtures().join("examples"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();

    let mut count = 0;
    for path in files {
        let message: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let name = if let Some(method) = message.get("method").and_then(Value::as_str) {
            let stem = stem(method);
            requests.insert(message["id"].clone(), stem);
            format!("{stem}Request")
        } else if message.get("error").is_some() {
            "JSONRPCErrorResponse".to_owned()
        } else {
            let stem = requests
                .get(&message["id"])
                .unwrap_or_else(|| panic!("{} has no matching request", path.display()));
            format!("{stem}ResultResponse")
        };
        assert_valid(&name, &message);
        if name == "ReadResourceResultResponse" && message["result"]["resultType"] == "complete" {
            assert_valid("ReadResourceResult", &message["result"]);
        }
        count += 1;
    }
    assert_eq!(count, 16, "the vendored specification has 16 examples");
}

#[test]
fn directory_fixtures_enforce_the_cache_envelope() {
    let read = |name: &str| -> Value {
        serde_json::from_str(
            &std::fs::read_to_string(fixtures().join(format!("{name}.json"))).unwrap(),
        )
        .unwrap()
    };
    assert_valid("ReadResourceDirectoryResult", &read("directory-result"));
    for (name, missing) in [
        ("directory-result-missing-ttl", "ttlMs"),
        ("directory-result-missing-cache-scope", "cacheScope"),
    ] {
        let value = read(name);
        let validator = validator("ReadResourceDirectoryResult");
        assert!(!validator.is_valid(&value), "{name} must be invalid");
        let mentions_missing = validator.iter_errors(&value).any(|error| {
            matches!(
                error.kind(),
                jsonschema::error::ValidationErrorKind::Required { property }
                    if property == &json!(missing)
            )
        });
        assert!(mentions_missing, "{name} should name {missing}: {value}");
    }

    let mut invalid = read("directory-result");
    invalid["ttlMs"] = json!(-1);
    assert!(!validator("ReadResourceDirectoryResult").is_valid(&invalid));
    let mut invalid = read("directory-result");
    invalid["cacheScope"] = json!("shared");
    assert!(!validator("ReadResourceDirectoryResult").is_valid(&invalid));
}

#[cfg(feature = "server")]
mod server {
    use super::*;
    use turbomcp_core::{JsonRpcMessage, JsonRpcRequest, RequestContext};
    use turbomcp_ext_skills::{CacheScope, SkillCatalog, SkillsExtension};
    use turbomcp_server::{Extension, ExtensionRequest};

    fn catalog() -> SkillCatalog {
        let frontmatter = json!({
            "name": "refunds",
            "description": "Process refunds",
            "license": "Apache-2.0"
        })
        .as_object()
        .unwrap()
        .clone();
        SkillCatalog::builder()
        .skill(Skill::new("skill://refunds/SKILL.md", frontmatter))
        .file(
            "skill://refunds/SKILL.md",
            b"---\nname: refunds\ndescription: Process refunds\nlicense: Apache-2.0\n---\n# Refunds\n"
                .to_vec(),
        )
        .file(
            "skill://refunds/examples/email.md",
            b"Subject: refund\n".to_vec(),
        )
        .build()
        .unwrap()
    }

    async fn dispatch(extension: &SkillsExtension, method: &str, params: Value) -> Value {
        let request = ExtensionRequest::new(
            JsonRpcRequest::new(1, method, Some(params)),
            RequestContext::default(),
        );
        match extension.dispatch(request).await {
            JsonRpcMessage::Response(response) => {
                assert!(response.error.is_none(), "unexpected error: {response:?}");
                response.result.unwrap()
            }
            other => panic!("expected response, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn our_list_get_and_directory_results_validate() {
        let extension = SkillsExtension::new(catalog())
            .with_directory_read(true)
            .with_cache(60_000, CacheScope::Private);

        let listed = dispatch(&extension, SKILLS_LIST, json!({})).await;
        assert_valid("ListSkillsResult", &listed);
        for skill in listed["skills"].as_array().unwrap() {
            assert_valid("Skill", skill);
        }

        let got = dispatch(
            &extension,
            SKILLS_GET,
            json!({ "uri": "skill://refunds/SKILL.md" }),
        )
        .await;
        assert_valid("GetSkillResult", &got);

        let directory = dispatch(
            &extension,
            RESOURCES_DIRECTORY_READ,
            json!({ "uri": "skill://refunds" }),
        )
        .await;
        assert_valid("ReadResourceDirectoryResult", &directory);
    }
}

#[test]
fn dynamic_skills_and_arbitrary_frontmatter_validate() {
    let mut frontmatter = serde_json::Map::new();
    frontmatter.insert("name".into(), json!("reports"));
    frontmatter.insert("description".into(), json!("Build reports"));
    frontmatter.insert(
        "metadata".into(),
        json!({ "vendor.example/extra": [true, 1, null] }),
    );
    let skill = Skill::dynamic("skill://reports/SKILL.md", frontmatter);
    assert_valid("Skill", &serde_json::to_value(skill).unwrap());
}

#[test]
fn the_extension_id_is_the_stable_id() {
    assert_eq!(EXTENSION_ID, "io.modelcontextprotocol/skills");
}
