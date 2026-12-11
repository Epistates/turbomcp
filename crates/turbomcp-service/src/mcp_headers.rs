//! Streamable HTTP request-metadata headers (transports spec §Request Metadata).
//!
//! The draft Streamable HTTP transport mirrors selected JSON-RPC body fields
//! into HTTP headers so intermediaries can route and inspect requests without
//! parsing the body: `MCP-Protocol-Version` (every POST), `Mcp-Method` (every
//! request), `Mcp-Name` (`tools/call` / `resources/read` / `prompts/get`), and
//! `Mcp-Param-{name}` (tool arguments annotated `x-mcp-header`). Headers are
//! pure **mirrors**: the body is authoritative, clients derive header values
//! from it, and servers validate equality — a mismatch is `400` + a
//! `HeaderMismatch` JSON-RPC error (`-32020`). Servers never source values
//! *from* headers.
//!
//! This module is what the client and the dispatcher share without knowing
//! about HTTP: the Base64 sentinel value codec and the body-value rendering
//! rules. The header names themselves are in `turbomcp-transport-http`.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;

/// The methods whose requests must carry an `Mcp-Name` header, with the body
/// field it mirrors (`params.name` or `params.uri`). This is the set a server
/// requires; see [`routing_name_field`] for what a client sends.
#[must_use]
pub fn name_field_for(method: &str) -> Option<&'static str> {
    match method {
        "tools/call" | "prompts/get" => Some("name"),
        "resources/read" => Some("uri"),
        // Events (SEP-3415): every subscription-bearing method routes by the
        // event type. `events/list` has no name and carries no `Mcp-Name`.
        "events/poll" | "events/stream" | "events/subscribe" | "events/unsubscribe" => Some("name"),
        _ => None,
    }
}

/// The body field an `Mcp-Name` header mirrors for `method`, whether or not
/// the core spec requires it: [`name_field_for`]'s methods, plus the Tasks
/// extension's `tasks/get`/`tasks/update`/`tasks/cancel`, where "the client
/// MUST set the `Mcp-Name` header to the value of `params.taskId`" so a load
/// balancer can route a poll to the replica holding the task. A client sends
/// it for all of these; a server requires only the core ones, and checks the
/// rest when present.
#[must_use]
pub fn routing_name_field(method: &str) -> Option<&'static str> {
    name_field_for(method).or(match method {
        "tasks/get" | "tasks/update" | "tasks/cancel" => Some("taskId"),
        _ => None,
    })
}

/// Whether `value` can ride in an HTTP header as-is: visible ASCII, interior
/// spaces/tabs allowed, no leading/trailing whitespace, and not shaped like
/// the Base64 sentinel (which must itself be encoded to stay unambiguous).
#[must_use]
pub fn is_header_safe(value: &str) -> bool {
    if value.starts_with(' ')
        || value.starts_with('\t')
        || value.ends_with(' ')
        || value.ends_with('\t')
    {
        return false;
    }
    if value.starts_with("=?base64?") && value.ends_with("?=") {
        return false; // sentinel-shaped literal: encode to disambiguate
    }
    value
        .bytes()
        .all(|b| (0x21..=0x7e).contains(&b) || b == b' ' || b == b'\t')
}

/// Encode a value for an `Mcp-Name` / `Mcp-Param-*` header: as-is when
/// header-safe, else the Base64 sentinel `=?base64?{b64(utf8)}?=`.
#[must_use]
pub fn encode_value(value: &str) -> String {
    if is_header_safe(value) {
        value.to_owned()
    } else {
        format!("=?base64?{}?=", BASE64.encode(value.as_bytes()))
    }
}

/// Decode a header value that may use the Base64 sentinel. Returns `None` for
/// a malformed sentinel (invalid Base64 or non-UTF-8 payload) — servers treat
/// that as a validation failure.
#[must_use]
pub fn decode_value(value: &str) -> Option<String> {
    let Some(payload) = value
        .strip_prefix("=?base64?")
        .and_then(|rest| rest.strip_suffix("?="))
    else {
        return Some(value.to_owned());
    };
    let bytes = BASE64.decode(payload).ok()?;
    String::from_utf8(bytes).ok()
}

/// Render a JSON body value as its header string form (transports spec §Value
/// Encoding type conversion): strings as-is, integers as decimal (only within
/// the JavaScript safe range), booleans lowercase. `None` for any other shape
/// (`x-mcp-header` only applies to primitive `string`/`integer`/`boolean`
/// parameters — `number` is not permitted).
#[must_use]
pub fn render_argument(value: &serde_json::Value) -> Option<String> {
    const JS_SAFE: i64 = (1 << 53) - 1;
    match value {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => {
            let i = n.as_i64()?;
            (-JS_SAFE..=JS_SAFE).contains(&i).then(|| i.to_string())
        }
        serde_json::Value::Bool(b) => Some(if *b { "true" } else { "false" }.to_owned()),
        _ => None,
    }
}

/// One `x-mcp-header`-annotated parameter: the header-name portion (mirrored
/// as `Mcp-Param-{header}`) and the `properties` path to its value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeaderParam {
    /// Header-name portion, without the `Mcp-Param-` prefix.
    pub header: String,
    /// Path through `properties` keys to the value in the arguments.
    pub path: Vec<String>,
}

/// Collect `x-mcp-header` annotations from a JSON Schema, enforcing the
/// transport's constraints.
///
/// The annotation must be a header-name string, be case-insensitively unique,
/// apply only to primitive `string`/`integer`/`boolean` parameters (never
/// `number`), and sit on a property statically reachable through `properties`
/// chains. An annotation under `items`, composition/conditional keywords,
/// `$ref`, or `$defs` invalidates the whole definition: the caller must
/// exclude it and warn, rather than silently dropping the header.
///
/// # Errors
/// A description of the first violation.
pub fn header_params_from_schema(
    input_schema: &serde_json::Value,
) -> Result<Vec<HeaderParam>, String> {
    let mut found = Vec::new();
    scan(input_schema, true, &mut Vec::new(), &mut found)?;
    let mut seen = std::collections::HashSet::new();
    for param in &found {
        if !seen.insert(param.header.to_ascii_lowercase()) {
            return Err(format!(
                "duplicate x-mcp-header name {:?} (names are case-insensitively unique)",
                param.header
            ));
        }
    }
    Ok(found)
}

fn scan(
    node: &serde_json::Value,
    reachable: bool,
    path: &mut Vec<String>,
    found: &mut Vec<HeaderParam>,
) -> Result<(), String> {
    use serde_json::Value;

    let Value::Object(map) = node else {
        if let Value::Array(items) = node {
            for item in items {
                scan(item, false, path, found)?;
            }
        }
        return Ok(());
    };
    if let Some(annotation) = map.get("x-mcp-header") {
        if !reachable || path.is_empty() {
            return Err(format!(
                "x-mcp-header at {:?} is not statically reachable via `properties` chains",
                path.join(".")
            ));
        }
        let header = match annotation {
            Value::String(s) => s.clone(),
            _ => {
                return Err(format!(
                    "invalid x-mcp-header value at {:?}",
                    path.join(".")
                ));
            }
        };
        if !is_valid_header_name(&header) {
            return Err(format!(
                "x-mcp-header {header:?} at {:?} is not a valid header-name token",
                path.join(".")
            ));
        }
        let primitive = |t: &Value| matches!(t.as_str(), Some("string" | "integer" | "boolean"));
        let typed = match map.get("type") {
            Some(Value::Array(types)) => {
                let mut non_null = types.iter().filter(|t| t.as_str() != Some("null"));
                non_null.next().is_some_and(primitive) && non_null.next().is_none()
            }
            Some(t) => primitive(t),
            None => false,
        };
        if !typed {
            return Err(format!(
                "x-mcp-header at {:?} requires a primitive string/integer/boolean parameter",
                path.join(".")
            ));
        }
        found.push(HeaderParam {
            header,
            path: path.clone(),
        });
    }
    for (key, child) in map {
        if key == "properties" && reachable {
            if let Value::Object(props) = child {
                for (name, prop) in props {
                    path.push(name.clone());
                    scan(prop, true, path, found)?;
                    path.pop();
                }
            }
        } else if key != "x-mcp-header" {
            scan(child, false, path, found)?;
        }
    }
    Ok(())
}

/// Whether `name` is a valid `x-mcp-header` value: non-empty RFC 9110
/// field-name token characters only (`tchar`).
#[must_use]
pub fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A client routes task polls by id; a server requires `Mcp-Name` only
    /// where the core spec does.
    #[test]
    fn task_methods_route_by_task_id_but_are_not_required() {
        for method in ["tasks/get", "tasks/update", "tasks/cancel"] {
            assert_eq!(routing_name_field(method), Some("taskId"), "{method}");
            assert_eq!(name_field_for(method), None, "{method}");
        }
        assert_eq!(routing_name_field("tools/call"), Some("name"));
        assert_eq!(routing_name_field("resources/read"), Some("uri"));
        assert_eq!(routing_name_field("tools/list"), None);
    }

    /// Events route by `params.name`; `events/list` has none.
    #[test]
    fn event_methods_route_by_name() {
        for method in [
            "events/poll",
            "events/stream",
            "events/subscribe",
            "events/unsubscribe",
        ] {
            assert_eq!(name_field_for(method), Some("name"), "{method}");
            assert_eq!(routing_name_field(method), Some("name"), "{method}");
        }
        assert_eq!(name_field_for("events/list"), None);
        assert_eq!(routing_name_field("events/list"), None);
    }

    /// The spec's §Value Encoding examples table, verbatim.
    #[test]
    fn encoding_examples_from_the_spec() {
        assert_eq!(encode_value("us-west1"), "us-west1");
        assert_eq!(
            encode_value("Hello, 世界"),
            "=?base64?SGVsbG8sIOS4lueVjA==?="
        );
        assert_eq!(encode_value(" padded "), "=?base64?IHBhZGRlZCA=?=");
        assert_eq!(encode_value("line1\nline2"), "=?base64?bGluZTEKbGluZTI=?=");
        assert_eq!(
            encode_value("=?base64?literal?="),
            "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="
        );
    }

    #[test]
    fn decode_round_trips_and_rejects_malformed() {
        for original in ["us-west1", "Hello, 世界", " padded ", "=?base64?literal?="] {
            assert_eq!(
                decode_value(&encode_value(original)).as_deref(),
                Some(original)
            );
        }
        assert_eq!(decode_value("plain"), Some("plain".to_owned()));
        assert_eq!(decode_value("=?base64?!!!not-base64!!!?="), None);
    }

    #[test]
    fn render_argument_type_conversion() {
        assert_eq!(render_argument(&json!("s")).as_deref(), Some("s"));
        assert_eq!(render_argument(&json!(42)).as_deref(), Some("42"));
        assert_eq!(render_argument(&json!(-7)).as_deref(), Some("-7"));
        assert_eq!(render_argument(&json!(true)).as_deref(), Some("true"));
        assert_eq!(render_argument(&json!(false)).as_deref(), Some("false"));
        // `number` is not permitted; nor are composites; nor unsafe integers.
        assert_eq!(render_argument(&json!(1.5)), None);
        assert_eq!(render_argument(&json!({"a": 1})), None);
        assert_eq!(render_argument(&json!(9_007_199_254_740_993_i64)), None);
    }

    #[test]
    fn header_name_token_rules() {
        assert!(is_valid_header_name("Region"));
        assert!(is_valid_header_name("x-1_2.3"));
        assert!(!is_valid_header_name(""));
        assert!(!is_valid_header_name("has space"));
        assert!(!is_valid_header_name("crlf\r\n"));
        assert!(!is_valid_header_name("colon:"));
    }
}
