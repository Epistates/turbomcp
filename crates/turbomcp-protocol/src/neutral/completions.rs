use super::*;

// ---- completions --------------------------------------------------------------

/// Result of `completion/complete`: up to 100 suggested values.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct CompleteResult {
    /// Suggested completion values (spec caps at 100).
    pub values: Vec<String>,
    /// Total available, which may exceed `values.len()`.
    pub total: Option<u32>,
    /// Whether more values exist beyond those returned.
    pub has_more: Option<bool>,
    /// The result's `_meta` (empty = absent on the wire). Keys under
    /// `io.modelcontextprotocol/` belong to the protocol and the framework
    /// sets them, so a handler's are not sent.
    pub meta: Map<String, Value>,
    /// Top-level keys no revision of the spec defines here (a vendor's, an
    /// extension's), carried through so a gateway relays them. A key a
    /// revision declares is never written from here, so it can't shadow a field.
    pub extra: Map<String, Value>,
}

impl CompleteResult {
    /// Add one entry to the result's `_meta` (builder style).
    #[must_use]
    pub fn with_meta_entry(mut self, key: impl Into<String>, value: Value) -> Self {
        self.meta.insert(key.into(), value);
        self
    }

    /// A result carrying the given values.
    pub fn new(values: Vec<String>) -> Self {
        Self {
            extra: Map::new(),
            meta: Map::new(),
            values,
            total: None,
            has_more: None,
        }
    }

    /// Set the total count (builder style).
    #[must_use]
    pub fn with_total(mut self, total: u32) -> Self {
        self.total = Some(total);
        self
    }

    /// Set the has-more flag (builder style).
    #[must_use]
    pub fn with_has_more(mut self, has_more: bool) -> Self {
        self.has_more = Some(has_more);
        self
    }

    /// Cut the values to the schema's `maxItems: 100`, flagging the rest.
    ///
    /// Run on the way to every wire, because the cap is a schema constraint
    /// and a handler returning 101 otherwise emits a response its own client
    /// will refuse to parse. `has_more` is exactly the field for what was cut,
    /// so nothing is lost but the surplus itself — and `total`, if the handler
    /// set one, still reports how many there really are.
    pub(super) fn capped(mut self) -> Self {
        if self.values.len() > MAX_COMPLETION_VALUES {
            self.values.truncate(MAX_COMPLETION_VALUES);
            self.has_more = Some(true);
        }
        self
    }
}

/// `CompleteResult.completion.values` is `maxItems: 100` on every revision.
const MAX_COMPLETION_VALUES: usize = 100;

/// What a completion request is completing against.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CompletionReference {
    /// An argument of a prompt, by prompt name.
    #[non_exhaustive]
    Prompt {
        /// Prompt name.
        name: String,
    },
    /// A variable of a resource template, by URI (template).
    #[non_exhaustive]
    ResourceTemplate {
        /// Resource URI or URI template.
        uri: String,
    },
}

impl CompletionReference {
    /// An argument of the prompt `name`.
    #[must_use]
    pub fn prompt(name: impl Into<String>) -> Self {
        Self::Prompt { name: name.into() }
    }

    /// A variable of the resource template `uri`.
    #[must_use]
    pub fn resource_template(uri: impl Into<String>) -> Self {
        Self::ResourceTemplate { uri: uri.into() }
    }
}

/// The argument being completed: its name and the partial value typed so far.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CompletionArgument {
    /// Name of the argument.
    pub name: String,
    /// Partial value entered so far.
    pub value: String,
}

impl CompletionArgument {
    /// Construct from a name and partial value.
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }
}

/// `completion/complete` parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CompleteParams {
    /// What is being completed (a prompt or a resource template).
    pub reference: CompletionReference,
    /// The argument and its partial value.
    pub argument: CompletionArgument,
    /// Previously-resolved arguments (for multi-variable templates).
    pub context_arguments: BTreeMap<String, String>,
}

impl CompleteParams {
    /// Construct from a reference and the argument being completed.
    pub fn new(reference: CompletionReference, argument: CompletionArgument) -> Self {
        Self {
            reference,
            argument,
            context_arguments: BTreeMap::new(),
        }
    }
}
