//! Point the fields the protocol crate decodes leniently at its decoders
//! (`turbomcp_protocol::lenient`). typify has no per-field `deserialize_with`,
//! so this walks the generated syntax tree and adds one, keyed on the field's
//! type (and, for `ttlMs`, its wire name).
//!
//! - `f64` / `Option<f64>`: read through `serde_json::Number`, and written
//!   as an integer when whole. With `serde_json/arbitrary_precision` on
//!   anywhere in a build (feature unification), serde replays a decimal it
//!   buffered for an untagged enum or a `flatten` as serde_json's private
//!   number map, which a plain `f64` rejects: `annotations.priority: 0.5`
//!   failed the whole content block. And a progress of `50` was re-sent as
//!   `50.0`.
//! - `Option<serde_json::Value>`: present `null` is `Some(Null)`, not absent.
//!   `structuredContent` and `error.data` may be any JSON value, `null`
//!   included, and a proxy must re-send what it was sent.
//! - A named `i64` / `Option<i64>` field: a whole number however it is
//!   spelled. JSON Schema counts `1000.0` as an integer, and a Python peer
//!   computing `maxTokens` as a float sends exactly that; `3.5` still fails.
//!   A union's integer arm (`RequestId`) is left exact.
//! - `ttlMs`: negative or float-spelled values are tolerated (caching).

use quote::ToTokens;
use syn::visit_mut::{self, VisitMut};
use syn::{Field, LitStr, parse_quote};

/// Add the decoders to every matching field in `file`; returns how many.
pub fn apply(file: &mut syn::File) -> usize {
    let mut pass = Lenient(0);
    pass.visit_file_mut(file);
    pass.0
}

struct Lenient(usize);

impl VisitMut for Lenient {
    fn visit_field_mut(&mut self, field: &mut Field) {
        if let Some((key, name)) = codec(field) {
            let path = format!("crate::lenient::{name}");
            let key = quote::format_ident!("{key}");
            // typify marks a required-but-nullable field with
            // `deserialize_with = Option::deserialize`, so absence stays an
            // error. Ours replaces it, and that field gets no `default`.
            let required = take_option_deserialize(field);
            // A decoder replaces serde's "absent `Option` is `None`" rule, so
            // an optional field needs `default` back.
            let optional = compact(&field.ty).starts_with("::std::option::Option<");
            field
                .attrs
                .push(if optional && !required && !serde_has(field, "default") {
                    parse_quote!(#[serde(default, #key = #path)])
                } else {
                    parse_quote!(#[serde(#key = #path)])
                });
            self.0 += 1;
        }
        visit_mut::visit_field_mut(self, field);
    }
}

/// The serde attribute (`with` for a module of both directions,
/// `deserialize_with` for a decoder) and the `crate::lenient` item it names.
fn codec(field: &Field) -> Option<(&'static str, &'static str)> {
    match compact(&field.ty).as_str() {
        "f64" => Some(("with", "float")),
        "::std::option::Option<f64>" => Some(("with", "option_float")),
        "::std::option::Option<::serde_json::Value>" => Some(("deserialize_with", "present")),
        "u64" if renamed_to(field, "ttlMs") => Some(("deserialize_with", "ttl_ms")),
        "i64" if field.ident.is_some() => Some(("deserialize_with", "integer")),
        // Tuple enum variants (`RequestId`, `ProgressToken`, `ElicitResult`)
        // and newtype structs (`UnsupportedProtocolVersionErrorErrorCode`) stay
        // exact (no `1.0` float coercion), while still reading through
        // `serde_json::Number` so `serde_json/arbitrary_precision` works.
        "i64" => Some(("deserialize_with", "exact_integer")),
        "::std::option::Option<i64>" if field.ident.is_some() => {
            Some(("deserialize_with", "option_integer"))
        }
        _ => None,
    }
}

/// Remove a lone `#[serde(deserialize_with = "…Option::deserialize")]`;
/// whether there was one.
fn take_option_deserialize(field: &mut Field) -> bool {
    let before = field.attrs.len();
    field.attrs.retain(|attr| {
        let text: String = attr
            .to_token_stream()
            .to_string()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        !(text.starts_with("#[serde(deserialize_with=")
            && text.ends_with("option::Option::deserialize\")]"))
    });
    field.attrs.len() != before
}

fn compact(ty: &syn::Type) -> String {
    ty.to_token_stream()
        .to_string()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect()
}

/// Whether a `#[serde(...)]` on `field` sets `key` (bare or `key = …`).
fn serde_has(field: &Field, key: &str) -> bool {
    serde_value(field, key).is_some()
}

fn renamed_to(field: &Field, name: &str) -> bool {
    serde_value(field, "rename").flatten().as_deref() == Some(name)
}

/// `Some(Some(v))` for `key = "v"`, `Some(None)` for a bare `key`.
fn serde_value(field: &Field, key: &str) -> Option<Option<String>> {
    let mut found = None;
    for attr in field.attrs.iter().filter(|a| a.path().is_ident("serde")) {
        let _ = attr.parse_nested_meta(|meta| {
            let value = if meta.input.peek(syn::Token![=]) {
                let expr: syn::Expr = meta.value()?.parse()?;
                match expr {
                    syn::Expr::Lit(syn::ExprLit {
                        lit: syn::Lit::Str(s),
                        ..
                    }) => Some(LitStr::value(&s)),
                    _ => None,
                }
            } else {
                None
            };
            if meta.path.is_ident(key) {
                found = Some(value);
            }
            Ok(())
        });
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn applied(src: &str) -> String {
        let mut file: syn::File = syn::parse_str(src).unwrap();
        apply(&mut file);
        prettyplease::unparse(&file)
    }

    #[test]
    fn floats_and_any_values_get_their_decoders() {
        let out = applied(
            r#"
            pub struct A {
                pub progress: f64,
                #[serde(skip_serializing_if = "::std::option::Option::is_none")]
                pub total: ::std::option::Option<f64>,
                #[serde(rename = "structuredContent", skip_serializing_if = "::std::option::Option::is_none")]
                pub structured: ::std::option::Option<::serde_json::Value>,
                #[serde(rename = "ttlMs", default)]
                pub ttl_ms: u64,
                pub count: u64,
                #[serde(rename = "maxTokens")]
                pub max_tokens: i64,
                pub ttl: ::std::option::Option<i64>,
                #[serde(deserialize_with = "::std::option::Option::deserialize")]
                pub retained: ::std::option::Option<i64>,
            }
            pub enum V { Number(f64), Integer(i64) }
            "#,
        );
        assert!(out.contains("#[serde(with = \"crate::lenient::float\")]\n    pub progress: f64"));
        assert!(out.contains("#[serde(default, with = \"crate::lenient::option_float\")]"));
        assert!(out.contains("#[serde(default, deserialize_with = \"crate::lenient::present\")]"));
        // `ttlMs` already has `default`; a second one would be a serde error.
        assert!(out.contains(
            "#[serde(rename = \"ttlMs\", default)]\n    #[serde(deserialize_with = \"crate::lenient::ttl_ms\")]"
        ));
        assert!(out.contains("Number(#[serde(with = \"crate::lenient::float\")] f64)"));
        assert!(out.contains("#[serde(deserialize_with = \"crate::lenient::integer\")]"));
        assert!(
            out.contains(
                "#[serde(default, deserialize_with = \"crate::lenient::option_integer\")]"
            )
        );
        // A union's integer arm stays exact, while still decoding via Number.
        assert!(out.contains(
            "Integer(#[serde(deserialize_with = \"crate::lenient::exact_integer\")] i64)"
        ));
        // Required but nullable: typify's decoder is replaced, no `default`.
        assert!(!out.contains("Option::deserialize"));
        assert!(out.contains(
            "#[serde(deserialize_with = \"crate::lenient::option_integer\")]\n    pub retained"
        ));
        assert_eq!(out.matches("crate::lenient::").count(), 9);
    }

    #[test]
    fn preserves_custom_default_and_leaves_plain_u64_untouched() {
        let out = applied(
            r#"
            pub struct B {
                #[serde(default = "custom_float")]
                pub score: ::std::option::Option<f64>,
                #[serde(rename = "sizeBytes")]
                pub size_bytes: u64,
            }
            "#,
        );
        assert!(out.contains("#[serde(default = \"custom_float\")]"));
        assert!(out.contains("#[serde(with = \"crate::lenient::option_float\")]"));
        assert!(!out.contains("default, with"));
        assert!(!out.contains("ttl_ms"));
    }
}
