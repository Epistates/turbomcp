//! `SKILL.md` frontmatter parsing: YAML in, verbatim JSON out.

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};
use std::fmt;
use thiserror::Error;

/// Why a `SKILL.md` has no usable frontmatter.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum FrontmatterError {
    /// The file is not UTF-8.
    #[error("SKILL.md is not valid UTF-8: {0}")]
    Utf8(#[from] std::string::FromUtf8Error),
    /// The file does not start with a `---` delimited YAML block.
    #[error("SKILL.md must begin with a `---` YAML frontmatter block")]
    Missing,
    /// The YAML is not a JSON-compatible object.
    #[error("SKILL.md frontmatter is not a JSON object: {0}")]
    NotObject(String),
    /// A required Agent Skills field is missing or not a string.
    #[error("SKILL.md frontmatter requires a string `{0}`")]
    RequiredField(&'static str),
    /// The YAML could not be parsed.
    #[error("SKILL.md frontmatter is invalid YAML: {0}")]
    Yaml(String),
}

/// Parse the YAML frontmatter of a `SKILL.md` into its JSON object, preserving
/// every field the author wrote.
pub(crate) fn parse(bytes: &[u8]) -> Result<Map<String, Value>, FrontmatterError> {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => {
            return Err(FrontmatterError::Utf8(
                String::from_utf8(bytes.to_vec()).expect_err("already failed str::from_utf8"),
            ));
        }
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let yaml = frontmatter_block(text).ok_or(FrontmatterError::Missing)?;
    let value = serde_saphyr::from_str::<StrictJson>(yaml)
        .map_err(|e| FrontmatterError::Yaml(e.to_string()))?
        .0;
    let Value::Object(map) = value else {
        return Err(FrontmatterError::NotObject(value.to_string()));
    };
    for required in ["name", "description"] {
        if !map
            .get(required)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            return Err(FrontmatterError::RequiredField(required));
        }
    }
    Ok(map)
}

struct StrictJson(Value);

impl<'de> Deserialize<'de> for StrictJson {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer
            .deserialize_any(StrictJsonVisitor)
            .map(StrictJson)
    }
}

struct StrictJsonVisitor;

impl<'de> Visitor<'de> for StrictJsonVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON-compatible value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| E::custom("non-finite numbers are not JSON-compatible"))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(Value::String(value))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        StrictJson::deserialize(deserializer).map(|value| value.0)
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut values = Vec::with_capacity(sequence.size_hint().unwrap_or(0));
        while let Some(value) = sequence.next_element::<StrictJson>()? {
            values.push(value.0);
        }
        Ok(Value::Array(values))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut values = Map::with_capacity(map.size_hint().unwrap_or(0));
        while let Some(key) = map.next_key::<StrictKey>()? {
            let value = map.next_value::<StrictJson>()?;
            values.insert(key.0, value.0);
        }
        Ok(Value::Object(values))
    }
}

struct StrictKey(String);

impl<'de> Deserialize<'de> for StrictKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer
            .deserialize_any(StrictKeyVisitor)
            .map(StrictKey)
    }
}

struct StrictKeyVisitor;

impl Visitor<'_> for StrictKeyVisitor {
    type Value = String;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a string mapping key")
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(value.to_owned())
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(value)
    }
}

/// The text between the opening `---` and the next `---` line, or `None` when
/// the document does not start with one.
fn frontmatter_block(text: &str) -> Option<&str> {
    let mut lines = text.split_inclusive('\n');
    let first = lines.next()?;
    if first.trim_end() != "---" {
        return None;
    }
    let body_start = first.len();
    let mut offset = body_start;
    for line in lines {
        if line.trim_end() == "---" {
            return Some(&text[body_start..offset]);
        }
        offset += line.len();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_every_field() {
        let parsed = parse(
            b"---\nname: refunds\ndescription: Process refunds\nlicense: Apache-2.0\nmetadata:\n  team: billing\n---\n# Body\n",
        )
        .unwrap();
        assert_eq!(parsed["name"], "refunds");
        assert_eq!(parsed["license"], "Apache-2.0");
        assert_eq!(parsed["metadata"]["team"], "billing");
    }

    #[test]
    fn crlf_and_bom_are_accepted() {
        let parsed =
            parse(b"\xef\xbb\xbf---\r\nname: refunds\r\ndescription: Process refunds\r\n---\r\n")
                .unwrap();
        assert_eq!(parsed["name"], "refunds");
    }

    #[test]
    fn required_fields_are_enforced() {
        assert!(matches!(
            parse(b"---\nname: refunds\n---\n"),
            Err(FrontmatterError::RequiredField("description"))
        ));
    }

    #[test]
    fn duplicate_and_non_string_keys_are_rejected() {
        assert!(
            parse(b"---\nname: refunds\nname: other\ndescription: Process refunds\n---\n").is_err()
        );
        assert!(
            parse(b"---\nname: refunds\ndescription: Process refunds\n1: value\n---\n").is_err()
        );
    }

    #[test]
    fn invalid_utf8_and_non_finite_numbers_are_rejected() {
        assert!(matches!(
            parse(&[0xff, 0xfe]),
            Err(FrontmatterError::Utf8(_))
        ));
        assert!(matches!(
            parse(b"---\nname: refunds\ndescription: ok\nscore: .nan\n---\n"),
            Err(FrontmatterError::Yaml(_))
        ));
        assert!(matches!(
            parse(b"---\n---\n"),
            Err(FrontmatterError::NotObject(_))
        ));
    }
}
