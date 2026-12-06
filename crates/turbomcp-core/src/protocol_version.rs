//! [`ProtocolVersion`] — the single representation of an MCP protocol version.
//!
//! Ground truth (verified against `reference/modelcontextprotocol/schema/`):
//! the published versions are `2024-11-05`, `2025-03-26`, `2025-06-18`,
//! `2025-11-25`, and `2026-07-28`.
//!
//! `2026-07-28` **froze** on 2026-07-28 (upstream tag `2026-07-28`, dated
//! directory `schema/2026-07-28/`), so it is a dated variant like every other
//! revision: [`ProtocolVersion::V2026_07_28`].

use alloc::string::{String, ToString};

/// An MCP protocol version.
///
/// `#[non_exhaustive]` so new versions can be added without a major bump.
/// Serializes to / deserializes from the wire string (e.g. `"2025-11-25"`,
/// `"2026-07-28"`); unrecognized strings round-trip through
/// [`ProtocolVersion::Unknown`] rather than failing to parse.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ProtocolVersion {
    /// `2024-11-05` — first stable revision.
    V2024_11_05,
    /// `2025-03-26` — added (and is the only version to have) JSON-RPC batches.
    V2025_03_26,
    /// `2025-06-18` — removed batches.
    V2025_06_18,
    /// `2025-11-25` — stateful, core Tasks, `initialize`/`ping`.
    V2025_11_25,
    /// `2026-07-28` — stateless model (`server/discover`,
    /// `subscriptions/listen`, MRTR), Tasks moved out to an extension.
    V2026_07_28,
    /// Any version string this build does not recognize.
    Unknown(String),
}

impl serde::Serialize for ProtocolVersion {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for ProtocolVersion {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct VersionVisitor;

        impl serde::de::Visitor<'_> for VersionVisitor {
            type Value = ProtocolVersion;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("an MCP protocol version string")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(ProtocolVersion::from_wire(v))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(ProtocolVersion::from(v))
            }
        }

        deserializer.deserialize_str(VersionVisitor)
    }
}

impl ProtocolVersion {
    /// The latest version this build targets.
    pub const LATEST: Self = Self::V2026_07_28;

    /// Versions v4 actively supports as first-class (others may still be
    /// negotiated/named, but are not first-class dispatch targets).
    ///
    /// Chronological, which is also the order they are advertised in
    /// `server/discover` and in an unsupported-version error's `supported`
    /// list.
    pub const SUPPORTED: &'static [Self] =
        &[Self::V2025_06_18, Self::V2025_11_25, Self::V2026_07_28];

    /// The stateful revisions: those that negotiate with an `initialize`
    /// handshake and carry per-session state, as opposed to the stateless
    /// per-request model.
    pub const STATEFUL: &'static [Self] = &[Self::V2025_06_18, Self::V2025_11_25];

    /// Whether this version uses the `initialize` handshake and per-session
    /// state (all published revisions prior to `2026-07-28`).
    #[must_use]
    pub const fn is_stateful(&self) -> bool {
        matches!(
            self,
            Self::V2024_11_05 | Self::V2025_03_26 | Self::V2025_06_18 | Self::V2025_11_25
        )
    }

    /// The stateless revisions: version and client state ride every request's
    /// `_meta`, and discovery is `server/discover`.
    pub const STATELESS: &'static [Self] = &[Self::V2026_07_28];

    /// Whether this version is a known stateless revision (see
    /// [`STATELESS`](Self::STATELESS)). An unknown version is neither stateful
    /// nor stateless: ask the positive question you mean.
    #[must_use]
    pub const fn is_stateless(&self) -> bool {
        matches!(self, Self::V2026_07_28)
    }

    /// Whether this version has **core** Tasks: the `tasks/*` methods, the
    /// `tasks` server capability, and `Tool.execution`.
    ///
    /// Only `2025-11-25`. `2025-06-18` predates Tasks entirely, and `2026-07-28`
    /// moved them out into an extension.
    #[must_use]
    pub const fn has_core_tasks(&self) -> bool {
        matches!(self, Self::V2025_11_25)
    }

    /// Whether this revision includes `icons` metadata (`2025-11-25` onwards).
    #[must_use]
    pub const fn supports_icons(&self) -> bool {
        matches!(self, Self::V2025_11_25 | Self::V2026_07_28)
    }

    /// Whether this revision includes URL-mode elicitation (`2025-11-25` onwards).
    #[must_use]
    pub const fn supports_url_elicitation(&self) -> bool {
        matches!(self, Self::V2025_11_25 | Self::V2026_07_28)
    }

    /// Whether this revision includes agentic sampling (multi-block messages,
    /// tool use/results, `SamplingMessage._meta`, `2025-11-25` onwards).
    #[must_use]
    pub const fn supports_agentic_sampling(&self) -> bool {
        matches!(self, Self::V2025_11_25 | Self::V2026_07_28)
    }

    /// Whether this revision includes the `capabilities.extensions` negotiation
    /// mechanism (`2026-07-28` onwards).
    #[must_use]
    pub const fn supports_extensions(&self) -> bool {
        matches!(self, Self::V2026_07_28)
    }

    /// Whether this revision spells `ResourceNotFound` as `-32002` (stateful
    /// revisions) rather than `-32602` (`2026-07-28` onwards).
    #[must_use]
    pub const fn uses_legacy_resource_not_found_code(&self) -> bool {
        self.is_stateful()
    }

    /// Whether this revision requires `"id"` on JSON-RPC error responses
    /// (`2025-06-18` and earlier).
    #[must_use]
    pub const fn requires_error_id_field(&self) -> bool {
        matches!(
            self,
            Self::V2024_11_05 | Self::V2025_03_26 | Self::V2025_06_18
        )
    }

    /// The wire string for this version.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::V2024_11_05 => "2024-11-05",
            Self::V2025_03_26 => "2025-03-26",
            Self::V2025_06_18 => "2025-06-18",
            Self::V2025_11_25 => "2025-11-25",
            Self::V2026_07_28 => "2026-07-28",
            Self::Unknown(s) => s,
        }
    }

    /// Parse a wire string into a [`ProtocolVersion`]. Unrecognized strings
    /// become [`ProtocolVersion::Unknown`] (never an error).
    #[must_use]
    pub fn from_wire(s: &str) -> Self {
        match s {
            "2024-11-05" => Self::V2024_11_05,
            "2025-03-26" => Self::V2025_03_26,
            "2025-06-18" => Self::V2025_06_18,
            "2025-11-25" => Self::V2025_11_25,
            "2026-07-28" => Self::V2026_07_28,
            other => Self::Unknown(other.to_string()),
        }
    }

    /// Whether this build supports `self` as a first-class dispatch target.
    #[must_use]
    pub const fn is_supported(&self) -> bool {
        matches!(
            self,
            Self::V2025_06_18 | Self::V2025_11_25 | Self::V2026_07_28
        )
    }

    /// Whether `self` names a *published* MCP protocol version this build
    /// recognizes (any variant other than [`ProtocolVersion::Unknown`]).
    ///
    /// Broader than [`is_supported`](Self::is_supported): an older revision such
    /// as `2025-03-26` is recognized but not a first-class dispatch target. A
    /// transport can tolerate a recognized version header (letting a session's
    /// negotiated version govern) while still rejecting an unrecognized string.
    #[must_use]
    pub const fn is_recognized(&self) -> bool {
        !matches!(self, Self::Unknown(_))
    }
}

impl core::fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl core::str::FromStr for ProtocolVersion {
    type Err = core::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::from_wire(s))
    }
}

impl From<String> for ProtocolVersion {
    /// Infallible: unrecognized strings map to [`ProtocolVersion::Unknown`]
    /// (reusing the owned `String`, no extra allocation).
    fn from(s: String) -> Self {
        match s.as_str() {
            "2024-11-05" => Self::V2024_11_05,
            "2025-03-26" => Self::V2025_03_26,
            "2025-06-18" => Self::V2025_06_18,
            "2025-11-25" => Self::V2025_11_25,
            "2026-07-28" => Self::V2026_07_28,
            _ => Self::Unknown(s),
        }
    }
}

impl From<ProtocolVersion> for String {
    fn from(v: ProtocolVersion) -> Self {
        match v {
            ProtocolVersion::Unknown(s) => s,
            other => other.as_str().to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    #[test]
    fn roundtrip_known_versions() {
        for v in [
            ProtocolVersion::V2025_11_25,
            ProtocolVersion::V2026_07_28,
            ProtocolVersion::V2025_06_18,
        ] {
            let s = serde_json::to_string(&v).unwrap();
            let back: ProtocolVersion = serde_json::from_str(&s).unwrap();
            assert_eq!(v, back);
        }
    }

    #[test]
    fn frozen_wire_string_is_correct() {
        assert_eq!(ProtocolVersion::V2026_07_28.as_str(), "2026-07-28");
        assert_eq!(
            serde_json::to_string(&ProtocolVersion::V2026_07_28).unwrap(),
            "\"2026-07-28\""
        );
    }

    #[test]
    fn unknown_roundtrips_not_errors() {
        let v: ProtocolVersion = serde_json::from_str("\"2099-01-01\"").unwrap();
        assert_eq!(v, ProtocolVersion::Unknown("2099-01-01".to_string()));
        assert_eq!(serde_json::to_string(&v).unwrap(), "\"2099-01-01\"");
    }

    #[test]
    fn display_matches_wire_string() {
        assert_eq!(ProtocolVersion::V2026_07_28.to_string(), "2026-07-28");
        assert_eq!(ProtocolVersion::V2025_11_25.to_string(), "2025-11-25");
        assert_eq!(
            ProtocolVersion::Unknown("2099-01-01".to_string()).to_string(),
            "2099-01-01"
        );
    }

    #[test]
    fn supported_set() {
        assert!(ProtocolVersion::V2025_11_25.is_supported());
        assert!(ProtocolVersion::V2026_07_28.is_supported());
        assert!(!ProtocolVersion::V2024_11_05.is_supported());
    }

    /// A version read from a borrowed string, an owned one, `FromStr` or
    /// JSON (escaped or not) is the same version, and it writes back as the
    /// string it was read from.
    #[test]
    fn every_way_of_reading_a_version_agrees() {
        use alloc::string::String;
        for wire in [
            "2024-11-05",
            "2025-03-26",
            "2025-06-18",
            "2025-11-25",
            "2026-07-28",
            "2099-01-01",
        ] {
            let version = ProtocolVersion::from_wire(wire);
            assert_eq!(
                wire.parse::<ProtocolVersion>(),
                Ok(version.clone()),
                "{wire}"
            );
            assert_eq!(ProtocolVersion::from(String::from(wire)), version, "{wire}");
            let owned: ProtocolVersion =
                serde_json::from_value(serde_json::Value::String(wire.into())).unwrap();
            assert_eq!(owned, version, "{wire}");
            let escaped = alloc::format!("\"{}\\u002d{}\"", &wire[..4], &wire[5..]);
            let escaped: ProtocolVersion = serde_json::from_str(&escaped).unwrap();
            assert_eq!(escaped, version, "{wire}");
            assert_eq!(String::from(version), wire);
        }
        assert!(serde_json::from_str::<ProtocolVersion>("20251125").is_err());
    }

    /// What each revision has, as the spec dates it.
    #[test]
    fn each_revision_has_what_the_spec_gives_it() {
        // icons, URL elicitation, agentic sampling, extensions,
        // `-32002` for a missing resource, `id` required on errors
        let table = [
            ("2024-11-05", [false, false, false, false, true, true]),
            ("2025-03-26", [false, false, false, false, true, true]),
            ("2025-06-18", [false, false, false, false, true, true]),
            ("2025-11-25", [true, true, true, false, true, false]),
            ("2026-07-28", [true, true, true, true, false, false]),
        ];
        for (wire, expected) in table {
            let v = ProtocolVersion::from_wire(wire);
            let has = [
                v.supports_icons(),
                v.supports_url_elicitation(),
                v.supports_agentic_sampling(),
                v.supports_extensions(),
                v.uses_legacy_resource_not_found_code(),
                v.requires_error_id_field(),
            ];
            assert_eq!(has, expected, "{wire}");
        }
    }

    #[test]
    fn recognized_is_broader_than_supported() {
        // Recognized but not a dispatch target (older revisions).
        assert!(ProtocolVersion::from_wire("2025-03-26").is_recognized());
        assert!(ProtocolVersion::from_wire("2024-11-05").is_recognized());
        assert!(!ProtocolVersion::from_wire("2025-03-26").is_supported());
        // Supported implies recognized.
        assert!(ProtocolVersion::V2025_11_25.is_recognized());
        assert!(ProtocolVersion::V2026_07_28.is_recognized());
        // A garbage string is neither.
        assert!(!ProtocolVersion::from_wire("nonsense").is_recognized());
    }
}
