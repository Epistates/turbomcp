//! Shared validation for event descriptors, including wire-only consumers.

use serde_json::Value;
use turbomcp_core::budget::{
    MAX_PATTERN_BACKTRACK, MAX_PATTERN_BYTES, MAX_PATTERN_DFA_BYTES, SchemaBudget,
    schema_within_budget,
};

use crate::{EventType, EventsConfigError};

/// A compiled event descriptor. Reuse this across occurrences of the same type.
pub struct EventSchemas {
    pub(crate) input: jsonschema::Validator,
    pub(crate) payload: jsonschema::Validator,
}

impl EventSchemas {
    /// Whether the subscription arguments satisfy the input schema.
    #[must_use]
    pub fn accepts_arguments(&self, arguments: &Value) -> bool {
        arguments.is_object() && self.input.is_valid(arguments)
    }

    /// Whether an occurrence's data satisfies the payload schema.
    #[must_use]
    pub fn accepts_payload(&self, data: &Value) -> bool {
        self.payload.is_valid(data)
    }
}

impl EventType {
    /// Compile both schemas using the same complexity limits as registered events.
    ///
    /// # Errors
    /// Returns the failing schema name and diagnostic for an invalid or oversized schema.
    pub fn compile_schemas(&self) -> Result<EventSchemas, EventsConfigError> {
        fn compile(schema: &Value) -> Result<jsonschema::Validator, String> {
            if !schema_within_budget(schema) {
                return Err(format!("schema exceeds budget ({SchemaBudget})"));
            }
            jsonschema::options()
                .offline()
                .with_pattern_options(
                    jsonschema::PatternOptions::fancy_regex()
                        .size_limit(MAX_PATTERN_BYTES)
                        .dfa_size_limit(MAX_PATTERN_DFA_BYTES)
                        .backtrack_limit(MAX_PATTERN_BACKTRACK),
                )
                .build(schema)
                .map_err(|error| error.to_string())
        }
        let invalid = |feature, reason| EventsConfigError::InvalidSchema {
            name: self.name.clone(),
            feature,
            reason,
        };
        Ok(EventSchemas {
            input: compile(&self.input_schema).map_err(|reason| invalid("input", reason))?,
            payload: compile(&self.payload_schema).map_err(|reason| invalid("payload", reason))?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn independent_schemas_apply_to_the_correct_side() {
        let mut event = EventType::new(
            "tick",
            "tick",
            json!({"required":["id"]}),
            json!({"type":"integer"}),
        );
        let schemas = event.compile_schemas().unwrap();
        assert!(schemas.accepts_arguments(&json!({"id": 1})));
        assert!(!schemas.accepts_arguments(&json!({})));
        assert!(!schemas.accepts_arguments(&json!(1)));
        assert!(schemas.accepts_payload(&json!(1)));
        assert!(!schemas.accepts_payload(&json!({"id": 1})));
        event.payload_schema = json!({"type":"invalid"});
        assert!(matches!(
            event.compile_schemas(),
            Err(EventsConfigError::InvalidSchema {
                feature: "payload",
                ..
            })
        ));
        event.input_schema =
            json!({"description": "x".repeat(turbomcp_core::budget::MAX_SCHEMA_STRING_BYTES + 1)});
        assert!(
            matches!(event.compile_schemas(), Err(EventsConfigError::InvalidSchema { feature: "input", reason, .. }) if reason.contains("budget"))
        );
    }

    #[test]
    fn external_https_relative_and_file_refs_fail_offline() {
        let https_rel = EventType::new(
            "tick",
            "tick",
            json!({
                "$id": "https://example.com/schemas/root.json",
                "type": "object",
                "properties": { "addr": { "$ref": "address.json" } }
            }),
            json!({ "type": "object" }),
        );
        assert!(matches!(
            https_rel.compile_schemas(),
            Err(EventsConfigError::InvalidSchema {
                feature: "input",
                ..
            })
        ));

        let file_ref = EventType::new(
            "tick",
            "tick",
            json!({ "type": "object" }),
            json!({
                "type": "object",
                "properties": { "secret": { "$ref": "file:///etc/passwd" } }
            }),
        );
        assert!(matches!(
            file_ref.compile_schemas(),
            Err(EventsConfigError::InvalidSchema {
                feature: "payload",
                ..
            })
        ));
    }
}
