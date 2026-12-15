//! Step-downs from the `2025-06-18` wire to `2025-03-26`, for what a client
//! sends a server on that revision.
//!
//! The client speaks `2025-03-26` only to servers that predate `2025-06-18`,
//! and reads their answers through the `2025-11-25` types, which accept a
//! `2025-03-26` message as it is: no field that revision requires was added
//! or renamed later. What it *sends* has to fit the older schema, so the
//! blocks it renders go through these. Each destructures its source with no
//! `..` pattern, so a field added to either wire is a compile error here until
//! someone decides what the older revision does with it.
//!
//! `2025-03-26` content has no `_meta`, and its annotations have no
//! `lastModified`: both are dropped.

use crate::v2025_03_26::types as v0326;
use crate::v2025_06_18::types as v06;

impl From<v06::Role> for v0326::Role {
    fn from(role: v06::Role) -> Self {
        match role {
            v06::Role::Assistant => Self::Assistant,
            v06::Role::User => Self::User,
        }
    }
}

impl From<v06::Annotations> for v0326::Annotations {
    fn from(annotations: v06::Annotations) -> Self {
        let v06::Annotations {
            audience,
            last_modified: _,
            priority,
        } = annotations;
        Self {
            audience: audience.into_iter().map(Into::into).collect(),
            priority,
        }
    }
}

impl From<v06::TextContent> for v0326::TextContent {
    fn from(content: v06::TextContent) -> Self {
        let v06::TextContent {
            annotations,
            meta: _,
            text,
            type_: v06::TextContentType::Text,
        } = content;
        Self {
            annotations: annotations.map(Into::into),
            text,
            type_: v0326::TextContentType::Text,
        }
    }
}

impl From<v06::ImageContent> for v0326::ImageContent {
    fn from(content: v06::ImageContent) -> Self {
        let v06::ImageContent {
            annotations,
            data,
            meta: _,
            mime_type,
            type_: v06::ImageContentType::Image,
        } = content;
        Self {
            annotations: annotations.map(Into::into),
            data,
            mime_type,
            type_: v0326::ImageContentType::Image,
        }
    }
}

impl From<v06::AudioContent> for v0326::AudioContent {
    fn from(content: v06::AudioContent) -> Self {
        let v06::AudioContent {
            annotations,
            data,
            meta: _,
            mime_type,
            type_: v06::AudioContentType::Audio,
        } = content;
        Self {
            annotations: annotations.map(Into::into),
            data,
            mime_type,
            type_: v0326::AudioContentType::Audio,
        }
    }
}

/// A content block a `2025-03-26` sampling message can carry: text, an
/// image or audio.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(untagged)]
pub enum SamplingBlock {
    /// Text.
    Text(v0326::TextContent),
    /// An image.
    Image(v0326::ImageContent),
    /// Audio.
    Audio(v0326::AudioContent),
}

impl SamplingBlock {
    /// Step `block` down, or `None` for a block the revision's sampling
    /// messages can't carry (a resource link or an embedded resource).
    #[must_use]
    pub fn from_block(block: v06::ContentBlock) -> Option<Self> {
        match block {
            v06::ContentBlock::TextContent(c) => Some(Self::Text(c.into())),
            v06::ContentBlock::ImageContent(c) => Some(Self::Image(c.into())),
            v06::ContentBlock::AudioContent(c) => Some(Self::Audio(c.into())),
            v06::ContentBlock::ResourceLink(_) | v06::ContentBlock::EmbeddedResource(_) => None,
        }
    }
}
