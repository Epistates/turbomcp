//! Step-downs from the `2025-03-26` wire to `2024-11-05`, for what a client
//! sends a server on that revision. See [`crate::v2025_03_26::convert`] for
//! why there are only step-downs, and only for what the client sends.
//!
//! `2024-11-05` has no audio content; a block of it has no form here.

use crate::v2024_11_05::types as v1105;
use crate::v2025_03_26::convert::SamplingBlock as Block0326;
use crate::v2025_03_26::types as v0326;

impl From<v0326::Role> for v1105::Role {
    fn from(role: v0326::Role) -> Self {
        match role {
            v0326::Role::Assistant => Self::Assistant,
            v0326::Role::User => Self::User,
        }
    }
}

impl From<v0326::TextContent> for v1105::TextContent {
    fn from(content: v0326::TextContent) -> Self {
        let v0326::TextContent {
            annotations,
            text,
            type_: v0326::TextContentType::Text,
        } = content;
        Self {
            annotations: annotations.map(|a| {
                let v0326::Annotations { audience, priority } = a;
                v1105::TextContentAnnotations {
                    audience: audience.into_iter().map(Into::into).collect(),
                    priority,
                }
            }),
            text,
            type_: v1105::TextContentType::Text,
        }
    }
}

impl From<v0326::ImageContent> for v1105::ImageContent {
    fn from(content: v0326::ImageContent) -> Self {
        let v0326::ImageContent {
            annotations,
            data,
            mime_type,
            type_: v0326::ImageContentType::Image,
        } = content;
        Self {
            annotations: annotations.map(|a| {
                let v0326::Annotations { audience, priority } = a;
                v1105::ImageContentAnnotations {
                    audience: audience.into_iter().map(Into::into).collect(),
                    priority,
                }
            }),
            data,
            mime_type,
            type_: v1105::ImageContentType::Image,
        }
    }
}

/// A content block a `2024-11-05` sampling message can carry: text or an
/// image.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(untagged)]
pub enum SamplingBlock {
    /// Text.
    Text(v1105::TextContent),
    /// An image.
    Image(v1105::ImageContent),
}

impl SamplingBlock {
    /// Step `block` down, or `None` for audio, which this revision predates.
    #[must_use]
    pub fn from_block(block: Block0326) -> Option<Self> {
        match block {
            Block0326::Text(c) => Some(Self::Text(c.into())),
            Block0326::Image(c) => Some(Self::Image(c.into())),
            Block0326::Audio(_) => None,
        }
    }
}
