use super::*;

// ---- attribute parsing -------------------------------------------------------

/// Parsed `icon(…)` specification; lowered with the resolved facade path at codegen time.
pub(super) struct IconSpec {
    pub(super) src: Expr,
    pub(super) mime_type: Option<Expr>,
    pub(super) sizes: Option<Vec<String>>,
    pub(super) theme: Option<IconThemeKind>,
}

#[derive(Clone, Copy)]
pub(super) enum IconThemeKind {
    Light,
    Dark,
}

impl IconSpec {
    pub(super) fn to_tokens_with(&self, facade: &TokenStream) -> TokenStream {
        let src = &self.src;
        if self.mime_type.is_none() && self.sizes.is_none() && self.theme.is_none() {
            return quote!(#facade::neutral::Icon::new(#src));
        }
        let mut sets = Vec::new();
        if let Some(m) = &self.mime_type {
            sets.push(quote!(__icon.mime_type = ::core::option::Option::Some(::core::convert::Into::into(#m));));
        }
        if let Some(sizes) = &self.sizes {
            sets.push(
                quote!(__icon.sizes = ::std::vec![#(::std::string::String::from(#sizes)),*];),
            );
        }
        if let Some(theme) = self.theme {
            let variant = match theme {
                IconThemeKind::Light => quote!(Light),
                IconThemeKind::Dark => quote!(Dark),
            };
            sets.push(quote!(__icon.theme = ::core::option::Option::Some(#facade::neutral::IconTheme::#variant);));
        }
        quote!({
            #[allow(unused_mut)]
            let mut __icon = #facade::neutral::Icon::new(#src);
            #(#sets)*
            __icon
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolVisibilityKind {
    Model,
    App,
}

impl ToolVisibilityKind {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "model" => Some(Self::Model),
            "app" => Some(Self::App),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::App => "app",
        }
    }
}

pub(super) struct UiToolSpec {
    pub(super) resource_uri: Option<LitStr>,
    pub(super) visibility: Vec<ToolVisibilityKind>,
}

impl UiToolSpec {
    pub(super) fn to_tokens_with(&self, facade: &TokenStream) -> TokenStream {
        let visibility: Vec<&str> = self
            .visibility
            .iter()
            .map(|visibility| visibility.as_str())
            .collect();
        match (&self.resource_uri, visibility.is_empty()) {
            (Some(uri), true) => quote!(.with_meta_entry(
                "ui",
                #facade::__macros::serde_json::json!({ "resourceUri": #uri }),
            )),
            (Some(uri), false) => quote!(.with_meta_entry(
                "ui",
                #facade::__macros::serde_json::json!({
                    "resourceUri": #uri,
                    "visibility": [#(#visibility),*],
                }),
            )),
            (None, false) => quote!(.with_meta_entry(
                "ui",
                #facade::__macros::serde_json::json!({
                    "visibility": [#(#visibility),*],
                }),
            )),
            (None, true) => TokenStream::new(),
        }
    }
}

/// Explicit `#[tool(task = ...)]` support mode.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TaskSupportKind {
    Optional,
    Required,
    Forbidden,
}

#[derive(Clone, Copy)]
pub(super) enum RoleKind {
    User,
    Assistant,
}

impl RoleKind {
    pub(super) fn to_tokens_with(self, facade: &TokenStream) -> TokenStream {
        match self {
            Self::User => quote!(#facade::neutral::Role::User),
            Self::Assistant => quote!(#facade::neutral::Role::Assistant),
        }
    }
}

pub(super) enum ServerArg {
    Crate(Span, syn::Path),
    Meta(Meta),
}

impl Parse for ServerArg {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        if input.peek(Token![crate]) {
            let kw: Token![crate] = input.parse()?;
            input.parse::<Token![=]>()?;
            let path: syn::Path = input.parse()?;
            return Ok(Self::Crate(kw.span(), path));
        }
        Ok(Self::Meta(input.parse()?))
    }
}

pub(super) fn set_once<T>(slot: &mut Option<T>, val: T, span: Span, key: &str) -> syn::Result<()> {
    if slot.is_some() {
        return Err(syn::Error::new(span, format!("duplicate `{key}` argument")));
    }
    *slot = Some(val);
    Ok(())
}

pub(super) struct ServerArgs {
    /// Optional explicit path to the `turbomcp` crate (`#[server(crate = ...)]`).
    pub(super) crate_path: Option<syn::Path>,
    /// Any `&str`-valued expression: a literal, `env!(…)`, `concat!(…)`,
    /// `include_str!(…)`, a `const`. Defaults to the crate's name.
    pub(super) name: Option<Expr>,
    /// Likewise; defaults to the crate's version.
    pub(super) version: Option<Expr>,
    pub(super) title: Option<Expr>,
    pub(super) instructions: Option<Expr>,
    /// `description = …` (`2025-11-25` onwards).
    pub(super) description: Option<Expr>,
    /// `website_url = …` (`2025-11-25` onwards).
    pub(super) website_url: Option<Expr>,
    /// `icon(…)`, each a parsed [`IconSpec`].
    pub(super) icons: Vec<IconSpec>,
    /// Wire strings from `protocols(…)`, paired with their spans for error
    /// reporting. Empty means "unset" — the server keeps the crate default
    /// (`ProtocolVersion::SUPPORTED`).
    pub(super) protocols: Vec<LitStr>,
}

impl ServerArgs {
    pub(super) fn parse(attr: TokenStream) -> syn::Result<Self> {
        let items = Punctuated::<ServerArg, Token![,]>::parse_terminated.parse2(attr)?;
        let mut crate_path = None;
        let mut name = None;
        let mut version = None;
        let mut title = None;
        let mut instructions = None;
        let mut description = None;
        let mut website_url = None;
        let mut icons = Vec::new();
        let mut protocols: Option<Vec<LitStr>> = None;
        for item in items {
            let m = match item {
                ServerArg::Crate(span, path) => {
                    set_once(&mut crate_path, path, span, "crate")?;
                    continue;
                }
                ServerArg::Meta(m) => m,
            };
            let key = m
                .path()
                .get_ident()
                .map(ToString::to_string)
                .unwrap_or_default();
            if key == "icon" {
                icons.push(icon_arg(&m)?);
                continue;
            }
            if key == "protocols" {
                let Meta::List(list) = &m else {
                    return Err(syn::Error::new(
                        m.span(),
                        "expected `protocols(\"2025-11-25\", …)`",
                    ));
                };
                let lits =
                    list.parse_args_with(Punctuated::<LitStr, Token![,]>::parse_terminated)?;
                if lits.is_empty() {
                    return Err(syn::Error::new(
                        list.span(),
                        "`protocols(…)` needs at least one version — a server that \
                         accepts none can answer nothing",
                    ));
                }
                set_once(
                    &mut protocols,
                    lits.into_iter().collect(),
                    m.path().span(),
                    "protocols",
                )?;
                continue;
            }
            let Meta::NameValue(nv) = &m else {
                return Err(syn::Error::new(
                    m.span(),
                    format!("expected `{key} = \"…\"`"),
                ));
            };
            let val = nv.value.clone();
            let span = m.path().span();
            match key.as_str() {
                "name" => set_once(&mut name, val, span, "name")?,
                "version" => set_once(&mut version, val, span, "version")?,
                "title" => set_once(&mut title, val, span, "title")?,
                "instructions" => set_once(&mut instructions, val, span, "instructions")?,
                "description" => set_once(&mut description, val, span, "description")?,
                "website_url" => set_once(&mut website_url, val, span, "website_url")?,
                other => {
                    return Err(syn::Error::new(
                        span,
                        format!(
                            "unknown #[server] argument `{other}` (expected crate, name, version, \
                             title, description, website_url, icon, instructions, protocols)"
                        ),
                    ));
                }
            }
        }
        Ok(Self {
            crate_path,
            name,
            version,
            title,
            instructions,
            description,
            website_url,
            icons,
            protocols: protocols.unwrap_or_default(),
        })
    }
}

/// The `ProtocolVersion` variant path for a wire string in `protocols(…)`.
///
/// The macro can't reach `ProtocolVersion::SUPPORTED` (it would be a runtime
/// value, and `supported_versions` returns `&'static [_]`), so the mapping
/// lives here. **When the draft freezes and `Draft` becomes a dated variant,
/// this table moves with it** — `protocols_accepts_every_supported_version`
/// in the facade tests fails if the two fall out of step.
pub(super) fn protocol_variant(
    wire: &LitStr,
    facade: &TokenStream,
) -> syn::Result<proc_macro2::TokenStream> {
    match wire.value().as_str() {
        "2025-06-18" => Ok(quote! { #facade::ProtocolVersion::V2025_06_18 }),
        "2025-11-25" => Ok(quote! { #facade::ProtocolVersion::V2025_11_25 }),
        "2026-07-28" => Ok(quote! { #facade::ProtocolVersion::V2026_07_28 }),
        other => Err(syn::Error::new(
            wire.span(),
            format!(
                "`{other}` is not a protocol version this build serves \
                 (expected \"2025-06-18\", \"2025-11-25\", or \"2026-07-28\")"
            ),
        )),
    }
}

/// A parsed marker attribute. `#[completion]` takes no arguments and has no
/// handler model of its own; the other three share one.
pub(super) enum Marker {
    Handler {
        kind: HandlerKind,
        /// The resolved description: an explicit `description = …`, else the
        /// bare-string shorthand, else the doc comment.
        desc: Option<Desc>,
        args: Box<MarkerArgs>,
    },
    Completion,
    /// `#[on_initialize]` / `#[on_cancelled]`: a lifecycle hook.
    Hook(Hook),
}

/// A lifecycle hook a method implements.
#[derive(Clone, Copy)]
pub(super) enum Hook {
    /// `McpServerCore::on_initialize`: `async fn(&self, &InitializeContext)
    /// -> McpResult<()>`.
    Initialize,
    /// `McpServerCore::on_cancelled`: `fn(&self, &CancelledContext,
    /// &RequestId, Option<&str>)`.
    Cancelled,
}

/// The methods implementing each hook, at most one each.
#[derive(Default)]
pub(super) struct Hooks {
    pub(super) initialize: Option<(Ident, Vec<Attribute>)>,
    pub(super) cancelled: Option<(Ident, Vec<Attribute>)>,
}

impl Hooks {
    pub(super) fn add(&mut self, hook: Hook, f: &ImplItemFn) -> syn::Result<()> {
        let (slot, name, wants_async) = match hook {
            Hook::Initialize => (&mut self.initialize, "#[on_initialize]", true),
            Hook::Cancelled => (&mut self.cancelled, "#[on_cancelled]", false),
        };
        if slot.is_some() {
            return Err(syn::Error::new(
                f.sig.ident.span(),
                format!("a #[server] takes at most one {name} method"),
            ));
        }
        if super::chooses_types(&f.sig.generics) {
            return Err(syn::Error::new_spanned(
                &f.sig.generics,
                format!("{name} methods may not declare generic parameters"),
            ));
        }
        if f.sig.asyncness.is_some() != wants_async {
            let shape = if wants_async {
                "`async fn(&self, ctx: &InitializeContext) -> McpResult<()>`"
            } else {
                "a plain (not `async`) `fn(&self, ctx: &CancelledContext, id: &RequestId, reason: Option<&str>)`: \
                 it runs as the notification is read"
            };
            return Err(syn::Error::new(f.sig.span(), format!("{name} is {shape}")));
        }
        match f.sig.inputs.first() {
            Some(FnArg::Receiver(r)) => check_receiver(r)?,
            _ => {
                return Err(syn::Error::new(
                    f.sig.span(),
                    format!("{name} methods must take `&self`"),
                ));
            }
        }
        let cfgs = f
            .attrs
            .iter()
            .filter(|a| a.path().is_ident("cfg"))
            .cloned()
            .collect();
        *slot = Some((f.sig.ident.clone(), cfgs));
        Ok(())
    }
}

/// Behavior-hint flags from `#[tool(read_only, destructive = false, …)]` —
/// each maps to the spec's `ToolAnnotations` (`None` = hint not declared).
#[derive(Default, Clone, Copy)]
pub(super) struct ToolHints {
    pub(super) read_only: Option<bool>,
    pub(super) destructive: Option<bool>,
    pub(super) idempotent: Option<bool>,
    pub(super) open_world: Option<bool>,
}

impl ToolHints {
    pub(super) fn any(&self) -> bool {
        self.read_only.is_some()
            || self.destructive.is_some()
            || self.idempotent.is_some()
            || self.open_world.is_some()
    }
}

/// Which marker an attribute belongs to. Gates the keys it accepts, so a
/// misplaced one is reported against *that* marker rather than the union of
/// everything any marker takes.
#[derive(Clone, Copy)]
pub(super) enum MarkerKind {
    Tool,
    Prompt,
    Resource,
}

impl MarkerKind {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Tool => "#[tool]",
            Self::Prompt => "#[prompt]",
            Self::Resource => "#[resource]",
        }
    }

    /// Whether this marker accepts the named key.
    pub(super) fn accepts(self, key: &str) -> bool {
        match self {
            Self::Tool => matches!(
                key,
                "description"
                    | "name"
                    | "title"
                    | "task"
                    | "defer_task"
                    | "scopes"
                    | "tags"
                    | "schema_extend"
                    | "read_only"
                    | "destructive"
                    | "idempotent"
                    | "open_world"
                    | "icon"
                    | "meta"
                    | "output_schema"
                    | "ui"
                    | "visibility"
                    | "boxed"
            ),
            Self::Prompt => matches!(
                key,
                "description" | "name" | "title" | "scopes" | "tags" | "icon" | "meta"
            ),
            Self::Resource => matches!(
                key,
                "description"
                    | "name"
                    | "title"
                    | "mime_type"
                    | "scopes"
                    | "tags"
                    | "icon"
                    | "meta"
                    | "size"
                    | "audience"
                    | "priority"
            ),
        }
    }

    /// The keys this marker accepts, for the "expected …" half of an error.
    pub(super) fn expected(self) -> &'static str {
        match self {
            Self::Tool => {
                "`description = \"…\"`, `name = \"…\"`, `title = \"…\"`, `task`, `defer_task`, \
                 `boxed`, `scopes(\"…\", …)`, `tags(\"…\", …)`, `schema_extend = \"{…}\"`, \
                 `icon(…)`, `meta(\"key\" = …)`, `output_schema = Type`, \
                 `ui = \"ui://…\"`, `visibility(app|model)`, or a behavior hint \
                 (`read_only`, `destructive`, `idempotent`, `open_world`)"
            }
            Self::Prompt => {
                "`description = \"…\"`, `name = \"…\"`, `title = \"…\"`, \
                 `scopes(\"…\", …)`, `tags(\"…\", …)`, `icon(…)`, or `meta(\"key\" = …)`"
            }
            Self::Resource => {
                "`description = \"…\"`, `name = \"…\"`, `title = \"…\"`, `mime_type = \"…\"`, \
                 `scopes(\"…\", …)`, `tags(\"…\", …)`, `icon(…)`, `meta(\"key\" = …)`, `size = N`, \
                 `audience(\"user\", …)`, or `priority = 0.0..=1.0`"
            }
        }
    }
}

/// One argument inside a marker attribute, with the span to blame for it.
///
/// Parsing is deliberately marker-agnostic — [`Punctuated::parse_terminated`]
/// takes a plain `Parse` impl, which can't see the marker — so an unrecognized
/// key becomes [`ArgKind::Unknown`] and the per-marker gate runs in
/// [`MarkerArgs::parse`], where the marker *is* known.
pub(super) struct MarkerArg {
    pub(super) span: Span,
    pub(super) kind: ArgKind,
}

/// A bare string (the URI on `#[resource]`, a description shorthand elsewhere),
/// `description` / `name` / `title` / `mime_type = "…"`, the `task` flag,
/// `scopes("…", …)` (required OAuth scopes), `tags("…", …)` (categorization),
/// or a behavior hint — `read_only` / `destructive` / `idempotent` /
/// `open_world`, each optionally `= true|false` (bare = `true`).
pub(super) enum ArgKind {
    Positional(LitStr),
    Desc(Expr),
    Name(LitStr),
    Title(Expr),
    MimeType(Expr),
    /// `task` / `task = "optional"` / `task = "required"` / `task = "forbidden"`.
    Task(TaskSupportKind),
    /// `defer_task`: the handler starts the task itself (`ctx.task.start()`).
    DeferTask,
    /// `boxed`: erase the handler future behind `Pin<Box<dyn Future + Send>>`.
    Boxed,
    Scopes(Vec<String>),
    Tags(Vec<String>),
    Hint(HintKind, bool),
    SchemaExtend(LitStr),
    /// A parsed `icon(…)` specification.
    Icon(IconSpec),
    /// `meta("key" = <json>, …)`: keys and `json!` value tokens.
    Meta(Vec<(LitStr, TokenStream)>),
    OutputSchema(Type),
    Size(Expr),
    Audience(Vec<RoleKind>),
    Priority(Expr),
    Ui(LitStr),
    Visibility(Vec<ToolVisibilityKind>),
    Unknown(String),
}

impl ArgKind {
    /// The key this argument was written as, for the per-marker gate.
    pub(super) fn key(&self) -> &str {
        match self {
            Self::Positional(_) => "",
            Self::Desc(_) => "description",
            Self::Name(_) => "name",
            Self::Title(_) => "title",
            Self::MimeType(_) => "mime_type",
            Self::Task(_) => "task",
            Self::DeferTask => "defer_task",
            Self::Boxed => "boxed",
            Self::Scopes(_) => "scopes",
            Self::Tags(_) => "tags",
            Self::Hint(k, _) => k.key(),
            Self::SchemaExtend(_) => "schema_extend",
            Self::Icon(_) => "icon",
            Self::Meta(_) => "meta",
            Self::OutputSchema(_) => "output_schema",
            Self::Size(_) => "size",
            Self::Audience(_) => "audience",
            Self::Priority(_) => "priority",
            Self::Ui(_) => "ui",
            Self::Visibility(_) => "visibility",
            Self::Unknown(k) => k,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum HintKind {
    ReadOnly,
    Destructive,
    Idempotent,
    OpenWorld,
}

impl HintKind {
    pub(super) fn from_key(key: &str) -> Option<Self> {
        match key {
            "read_only" => Some(Self::ReadOnly),
            "destructive" => Some(Self::Destructive),
            "idempotent" => Some(Self::Idempotent),
            "open_world" => Some(Self::OpenWorld),
            _ => None,
        }
    }

    pub(super) fn key(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Destructive => "destructive",
            Self::Idempotent => "idempotent",
            Self::OpenWorld => "open_world",
        }
    }
}

impl Parse for MarkerArg {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        if input.peek(LitStr) {
            let s: LitStr = input.parse()?;
            return Ok(Self {
                span: s.span(),
                kind: ArgKind::Positional(s),
            });
        }
        // `output_schema = Type` parses the RHS directly as a `syn::Type` so
        // generic types like `Vec<Item>` work (`syn::Meta::NameValue` only
        // parses `Expr`, which rejects un-turbofished generics).
        if input.peek(Ident) && input.peek2(Token![=]) {
            let fork = input.fork();
            let ident: Ident = fork.parse()?;
            if ident == "output_schema" {
                let ident: Ident = input.parse()?;
                let _eq: Token![=] = input.parse()?;
                let ty: Type = input.parse()?;
                return Ok(Self {
                    span: ident.span(),
                    kind: ArgKind::OutputSchema(ty),
                });
            }
        }
        let meta: Meta = input.parse()?;
        let span = meta.path().span();
        let key = meta
            .path()
            .get_ident()
            .map(ToString::to_string)
            .unwrap_or_default();
        // `task` is a flag; the rest take a value, so their shape is checked here
        // and the marker gate (which key belongs on which marker) runs later.
        let kind = match key.as_str() {
            "task" => ArgKind::Task(task_support(&meta)?),
            "defer_task" => match &meta {
                Meta::Path(_) => ArgKind::DeferTask,
                _ => {
                    return Err(syn::Error::new(
                        meta.span(),
                        "`defer_task` is a flag: write it bare",
                    ));
                }
            },
            "boxed" => match &meta {
                Meta::Path(_) => ArgKind::Boxed,
                _ => {
                    return Err(syn::Error::new(
                        meta.span(),
                        "`boxed` is a flag: write it bare",
                    ));
                }
            },
            "description" => ArgKind::Desc(name_value_expr(&meta, &key)?),
            "name" => ArgKind::Name(name_value_lit(&meta, &key)?),
            "title" => ArgKind::Title(name_value_expr(&meta, &key)?),
            "mime_type" => ArgKind::MimeType(name_value_expr(&meta, &key)?),
            "scopes" => ArgKind::Scopes(nonempty_string_list(&meta, &key)?),
            "tags" => ArgKind::Tags(nonempty_string_list(&meta, &key)?),
            "schema_extend" => ArgKind::SchemaExtend(name_value_lit(&meta, &key)?),
            "icon" => ArgKind::Icon(icon_arg(&meta)?),
            "meta" => ArgKind::Meta(meta_arg(&meta)?),
            "output_schema" => {
                return Err(syn::Error::new(
                    meta.span(),
                    "expected `output_schema = Type`",
                ));
            }
            "size" => ArgKind::Size(name_value_expr(&meta, &key)?),
            "audience" => ArgKind::Audience(audience_arg(&meta)?),
            "priority" => ArgKind::Priority(priority_arg(&meta)?),
            "ui" => ArgKind::Ui(ui_arg(&meta)?),
            "visibility" => ArgKind::Visibility(visibility_arg(&meta)?),
            _ => match HintKind::from_key(&key) {
                Some(hint) => ArgKind::Hint(hint, hint_value(&meta)?),
                None => ArgKind::Unknown(key),
            },
        };
        Ok(Self { span, kind })
    }
}

/// `.with_meta_entry(key, [values…])`, or nothing when `values` is empty — an
/// empty array in `_meta` would be a distinct-looking value every reader then
/// has to special-case.
pub(super) fn string_meta(
    values: &[String],
    key: TokenStream,
    facade: &TokenStream,
) -> Option<TokenStream> {
    if values.is_empty() {
        return None;
    }
    Some(quote!(.with_meta_entry(
        #key,
        #facade::__macros::serde_json::json!([#(#values),*]),
    )))
}

/// The strings inside a list-shaped argument — `scopes("a", "b")`,
/// `tags("a", "b")`.
pub(super) fn string_list(meta: &Meta, key: &str) -> syn::Result<Vec<String>> {
    match meta {
        Meta::List(list) => {
            let lits = list.parse_args_with(Punctuated::<LitStr, Token![,]>::parse_terminated)?;
            Ok(lits.iter().map(LitStr::value).collect())
        }
        _ => Err(syn::Error::new(
            meta.path().span(),
            format!("expected `{key}(\"…\", …)`"),
        )),
    }
}

/// [`string_list`], rejecting an empty string. A tag is a lookup key — an empty
/// one can't be matched deliberately, so it is always a mistake, and catching it
/// here beats shipping an unmatchable `_meta` entry.
pub(super) fn nonempty_string_list(meta: &Meta, key: &str) -> syn::Result<Vec<String>> {
    let Meta::List(list) = meta else {
        return string_list(meta, key);
    };
    let lits = list.parse_args_with(Punctuated::<LitStr, Token![,]>::parse_terminated)?;
    for lit in &lits {
        if lit.value().is_empty() {
            return Err(syn::Error::new(
                lit.span(),
                format!("a {key} entry is empty"),
            ));
        }
    }
    Ok(lits.iter().map(LitStr::value).collect())
}

/// The boolean a behavior hint declares: bare (`read_only`) means `true`;
/// `destructive = false` declares the hint *false*, which is distinct from
/// leaving it unset — the spec's defaults differ.
pub(super) fn hint_value(meta: &Meta) -> syn::Result<bool> {
    match meta {
        Meta::Path(_) => Ok(true),
        Meta::NameValue(nv) => match &nv.value {
            Expr::Lit(ExprLit {
                lit: Lit::Bool(b), ..
            }) => Ok(b.value),
            other => Err(syn::Error::new(other.span(), "expected `true` or `false`")),
        },
        Meta::List(l) => Err(syn::Error::new(
            l.span(),
            "behavior hints take no list — use the bare flag or `= true|false`",
        )),
    }
}

/// The string literal of `key = "…"`, blaming the key when the shape is wrong.
pub(super) fn name_value_lit(meta: &Meta, key: &str) -> syn::Result<LitStr> {
    let Meta::NameValue(nv) = meta else {
        return Err(syn::Error::new(
            meta.span(),
            format!("expected `{key} = \"…\"`"),
        ));
    };
    match &nv.value {
        Expr::Lit(ExprLit {
            lit: Lit::Str(s), ..
        }) => Ok(s.clone()),
        other => Err(syn::Error::new(other.span(), "expected a string literal")),
    }
}

/// `task` alone or `task = "optional"` is `Optional`; `task = "required"` is
/// `Required`; `task = "forbidden"` is `Forbidden`.
pub(super) fn task_support(meta: &Meta) -> syn::Result<TaskSupportKind> {
    match meta {
        Meta::Path(_) => Ok(TaskSupportKind::Optional),
        Meta::NameValue(_) => {
            let value = name_value_str(meta, "task")?;
            match value.as_str() {
                "optional" => Ok(TaskSupportKind::Optional),
                "required" => Ok(TaskSupportKind::Required),
                "forbidden" => Ok(TaskSupportKind::Forbidden),
                _ => Err(syn::Error::new(
                    meta.span(),
                    format!(
                        "`task` is `task`, `task = \"optional\"`, `task = \"required\"`, or `task = \"forbidden\"`, not `{value}`"
                    ),
                )),
            }
        }
        Meta::List(_) => Err(syn::Error::new(
            meta.span(),
            "`task` is `task`, `task = \"optional\"`, `task = \"required\"`, or `task = \"forbidden\"`",
        )),
    }
}

/// The value of `key = …`: any expression (a literal, `env!`, `concat!`,
/// `include_str!`, a `const`), blaming the key when the shape is wrong.
pub(super) fn name_value_expr(meta: &Meta, key: &str) -> syn::Result<Expr> {
    match meta {
        Meta::NameValue(nv) => Ok(nv.value.clone()),
        _ => Err(syn::Error::new(
            meta.span(),
            format!("expected `{key} = …`"),
        )),
    }
}

/// `icon("src")` or `icon(src = …, mime_type = …, sizes("48x48", …),
/// theme = "light" | "dark")`, as a parsed [`IconSpec`].
pub(super) fn icon_arg(meta: &Meta) -> syn::Result<IconSpec> {
    let Meta::List(list) = meta else {
        return Err(syn::Error::new(
            meta.span(),
            "expected `icon(\"https://…\")` or `icon(src = …, …)`",
        ));
    };
    if let Ok(src) = parse2::<LitStr>(list.tokens.clone()) {
        return Ok(IconSpec {
            src: Expr::Lit(ExprLit {
                attrs: Vec::new(),
                lit: Lit::Str(src),
            }),
            mime_type: None,
            sizes: None,
            theme: None,
        });
    }
    let parts = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;
    let mut src = None;
    let mut mime_type = None;
    let mut sizes = None;
    let mut theme = None;
    for part in &parts {
        let key = part
            .path()
            .get_ident()
            .map(ToString::to_string)
            .unwrap_or_default();
        let span = part.path().span();
        match key.as_str() {
            "src" => set_once(&mut src, name_value_expr(part, "src")?, span, "src")?,
            "mime_type" => {
                set_once(
                    &mut mime_type,
                    name_value_expr(part, "mime_type")?,
                    span,
                    "mime_type",
                )?;
            }
            "sizes" => {
                set_once(&mut sizes, string_list(part, "sizes")?, span, "sizes")?;
            }
            "theme" => {
                let lit = name_value_lit(part, "theme")?;
                let parsed = match lit.value().as_str() {
                    "light" => IconThemeKind::Light,
                    "dark" => IconThemeKind::Dark,
                    _ => {
                        return Err(syn::Error::new(
                            lit.span(),
                            "an icon's `theme` is \"light\" or \"dark\"",
                        ));
                    }
                };
                set_once(&mut theme, parsed, span, "theme")?;
            }
            other => {
                return Err(syn::Error::new(
                    span,
                    format!("unknown icon key `{other}` (expected src, mime_type, sizes, theme)"),
                ));
            }
        }
    }
    let src = src.ok_or_else(|| syn::Error::new(list.span(), "an icon needs a `src`"))?;
    Ok(IconSpec {
        src,
        mime_type,
        sizes,
        theme,
    })
}

/// `meta("key" = <json>, …)`. A value is anything `json!` takes: a literal,
/// `{ … }`, `[ … ]`, an expression. The spec reserves the
/// `io.modelcontextprotocol/` prefix, and TurboMCP sets `io.turbomcp/` itself
/// (`tags(…)`, `scopes(…)`), so neither is accepted here.
pub(super) fn meta_arg(meta: &Meta) -> syn::Result<Vec<(LitStr, TokenStream)>> {
    struct Entry(LitStr, TokenStream);
    impl Parse for Entry {
        fn parse(input: ParseStream) -> syn::Result<Self> {
            let key: LitStr = input.parse()?;
            input.parse::<Token![=]>()?;
            let mut value = TokenStream::new();
            while !input.is_empty() && !input.peek(Token![,]) {
                let tt: proc_macro2::TokenTree = input.parse()?;
                value.extend([tt]);
            }
            if value.is_empty() {
                return Err(input.error("expected a value after `=`"));
            }
            Ok(Self(key, value))
        }
    }
    let Meta::List(list) = meta else {
        return Err(syn::Error::new(
            meta.span(),
            "expected `meta(\"key\" = value, …)`",
        ));
    };
    let entries = list.parse_args_with(Punctuated::<Entry, Token![,]>::parse_terminated)?;
    entries
        .into_iter()
        .map(|Entry(key, value)| {
            let k = key.value();
            if is_reserved_meta_prefix(&k) {
                return Err(syn::Error::new(
                    key.span(),
                    format!(
                        "`{k}` is under a reserved `_meta` prefix (the spec's or TurboMCP's own)"
                    ),
                ));
            }
            Ok((key, value))
        })
        .collect()
}

/// Mirror `turbomcp_core::meta::is_reserved_mcp_prefix` + TurboMCP's own
/// `io.turbomcp/` / `turbomcp.org/` namespace at compile time.
fn is_reserved_meta_prefix(key: &str) -> bool {
    let Some((prefix, _)) = key.split_once('/') else {
        return false;
    };
    let labels: Vec<&str> = prefix.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    let is_mcp_label =
        |s: &str| s.eq_ignore_ascii_case("modelcontextprotocol") || s.eq_ignore_ascii_case("mcp");
    let is_turbomcp = |s: &str| s.eq_ignore_ascii_case("turbomcp");
    is_mcp_label(labels[1])
        || is_mcp_label(labels[labels.len() - 2])
        || (is_turbomcp(labels[1]) && labels[0].eq_ignore_ascii_case("io"))
        || (is_turbomcp(labels[labels.len() - 2])
            && labels[labels.len() - 1].eq_ignore_ascii_case("org"))
}

/// `audience("user", "assistant")`, as parsed [`RoleKind`]s.
pub(super) fn audience_arg(meta: &Meta) -> syn::Result<Vec<RoleKind>> {
    let Meta::List(list) = meta else {
        return string_list(meta, "audience").map(|_| Vec::new());
    };
    let lits = list.parse_args_with(Punctuated::<LitStr, Token![,]>::parse_terminated)?;
    lits.iter()
        .map(|lit| match lit.value().as_str() {
            "user" => Ok(RoleKind::User),
            "assistant" => Ok(RoleKind::Assistant),
            _ => Err(syn::Error::new(
                lit.span(),
                "an audience is \"user\" or \"assistant\"",
            )),
        })
        .collect()
}

/// `priority = 0.0..=1.0`, checked when it is a literal (including negative
/// literals like `-0.5`, and coercing integer `0`/`1` to `f64`).
pub(super) fn priority_arg(meta: &Meta) -> syn::Result<Expr> {
    let value = name_value_expr(meta, "priority")?;
    if matches!(
        &value,
        Expr::Unary(syn::ExprUnary {
            op: syn::UnOp::Neg(_),
            ..
        })
    ) {
        return Err(syn::Error::new(
            value.span(),
            "`priority` is a number from 0.0 to 1.0",
        ));
    }
    let literal_number = match &value {
        Expr::Lit(ExprLit { lit, .. }) => match lit {
            Lit::Float(f) => Some(
                matches!(f.suffix(), "" | "f64")
                    .then(|| f.base10_digits().parse::<f64>().ok())
                    .flatten(),
            ),
            Lit::Int(i) => Some(i.base10_parse::<f64>().ok()),
            _ => Some(None),
        },
        _ => None,
    };
    if let Some(parsed) = literal_number {
        let Some(n) = parsed.filter(|n| (0.0..=1.0).contains(n)) else {
            return Err(syn::Error::new(
                value.span(),
                "`priority` is a number from 0.0 to 1.0",
            ));
        };
        // Integer literals like `0` or `1` would fail f64 typecheck if emitted raw.
        if matches!(
            &value,
            Expr::Lit(ExprLit {
                lit: Lit::Int(_),
                ..
            })
        ) {
            let span = value.span();
            return parse2(quote_spanned!(span=> #n));
        }
    }
    Ok(value)
}

pub(super) fn name_value_str(meta: &Meta, key: &str) -> syn::Result<String> {
    name_value_lit(meta, key).map(|s| s.value())
}

/// Reject a `schema_extend` payload that isn't a JSON object, at the literal.
///
/// Parsing it here rather than at runtime means a typo is a compile error on
/// the offending string instead of a tool whose `inputSchema` is silently
/// wrong. The keys are deliberately *not* validated against a JSON Schema
/// vocabulary — SEP-2106's whole point is that a server passes through
/// keywords it does not itself interpret.
pub(super) fn validate_schema_extend(lit: &LitStr) -> syn::Result<()> {
    let text = lit.value();
    match serde_json::from_str::<serde_json::Value>(&text) {
        // An input schema is `type: "object"` by definition; overriding that
        // (or the dialect) can only produce a schema no client accepts.
        Ok(serde_json::Value::Object(map)) => {
            match ["type", "$schema"]
                .into_iter()
                .find(|k| map.contains_key(*k))
            {
                Some(key) => Err(syn::Error::new(
                    lit.span(),
                    format!(
                        "`schema_extend` can't set `{key}`: a tool's input schema is always an object"
                    ),
                )),
                None => Ok(()),
            }
        }
        Ok(_) => Err(syn::Error::new(
            lit.span(),
            "`schema_extend` must be a JSON object of schema keywords, e.g. \
             `schema_extend = r#\"{\"allOf\": [...]}\"#`",
        )),
        Err(e) => Err(syn::Error::new(
            lit.span(),
            format!("`schema_extend` is not valid JSON: {e}"),
        )),
    }
}

/// Everything a marker attribute can declare. Which fields may be set is gated
/// per marker by [`MarkerKind::accepts`], so one struct serves all three without
/// letting `#[prompt(task)]` through.
#[derive(Default)]
pub(super) struct MarkerArgs {
    /// The bare string, if any: the URI on `#[resource]`, otherwise a
    /// description shorthand.
    pub(super) positional: Option<LitStr>,
    pub(super) desc: Option<Expr>,
    /// `name = "…"` — kept as a literal so a bad name is reported at the
    /// literal rather than at the method.
    pub(super) name: Option<LitStr>,
    pub(super) title: Option<Expr>,
    pub(super) mime_type: Option<Expr>,
    pub(super) task_support: Option<TaskSupportKind>,
    /// `defer_task`, with where it was written.
    pub(super) defer_task: Option<Span>,
    /// `boxed`, with where it was written.
    pub(super) boxed: Option<Span>,
    pub(super) scopes: Vec<String>,
    pub(super) tags: Vec<String>,
    pub(super) hints: ToolHints,
    /// `schema_extend = "{…}"` — extra top-level JSON Schema keywords merged
    /// into the generated `inputSchema`. Kept as a literal so a malformed
    /// object is reported at the string.
    pub(super) schema_extend: Option<LitStr>,
    pub(super) icons: Vec<IconSpec>,
    pub(super) meta: Vec<(LitStr, TokenStream)>,
    pub(super) output_schema: Option<Type>,
    pub(super) size: Option<Expr>,
    pub(super) audience: Vec<RoleKind>,
    pub(super) priority: Option<Expr>,
    pub(super) ui: Option<UiToolSpec>,
    pub(super) visibility: Option<(Vec<ToolVisibilityKind>, Span)>,
}

impl MarkerArgs {
    /// Parse `#[m]`, `#[m = "…"]`, `#[m("…")]`, `#[m(key = "…", …)]`, and
    /// combinations, rejecting keys the marker does not accept and duplicate
    /// single-valued keys.
    pub(super) fn parse(attr: &Attribute, marker: MarkerKind) -> syn::Result<Self> {
        let mut parsed = Self::default();
        match &attr.meta {
            Meta::Path(_) => return Ok(parsed),
            Meta::NameValue(nv) => {
                parsed.desc = Some(nv.value.clone());
                return Ok(parsed);
            }
            Meta::List(_) => {}
        }
        let args = attr.parse_args_with(Punctuated::<MarkerArg, Token![,]>::parse_terminated)?;
        let mut seen_scopes = false;
        let mut seen_tags = false;
        let mut seen_audience = false;
        for a in args {
            let key = a.kind.key();
            if !key.is_empty() && !marker.accepts(key) {
                return Err(syn::Error::new(
                    a.span,
                    format!(
                        "`{key}` is not valid on {} — expected {}",
                        marker.label(),
                        marker.expected()
                    ),
                ));
            }
            match a.kind {
                ArgKind::Positional(s) => {
                    if parsed.positional.is_some() {
                        return Err(syn::Error::new(
                            a.span,
                            format!("{} takes at most one bare string", marker.label()),
                        ));
                    }
                    parsed.positional = Some(s);
                }
                ArgKind::Desc(s) => set_once(&mut parsed.desc, s, a.span, "description")?,
                ArgKind::Name(s) => set_once(&mut parsed.name, s, a.span, "name")?,
                ArgKind::Title(s) => set_once(&mut parsed.title, s, a.span, "title")?,
                ArgKind::MimeType(s) => set_once(&mut parsed.mime_type, s, a.span, "mime_type")?,
                ArgKind::Task(support) => {
                    set_once(&mut parsed.task_support, support, a.span, "task")?;
                }
                ArgKind::DeferTask => {
                    set_once(&mut parsed.defer_task, a.span, a.span, "defer_task")?;
                }
                ArgKind::Boxed => {
                    set_once(&mut parsed.boxed, a.span, a.span, "boxed")?;
                }
                ArgKind::Scopes(s) => {
                    if seen_scopes {
                        return Err(syn::Error::new(a.span, "duplicate `scopes` argument"));
                    }
                    seen_scopes = true;
                    parsed.scopes = s;
                }
                ArgKind::Tags(t) => {
                    if seen_tags {
                        return Err(syn::Error::new(a.span, "duplicate `tags` argument"));
                    }
                    seen_tags = true;
                    parsed.tags = t;
                }
                ArgKind::Hint(HintKind::ReadOnly, v) => {
                    set_once(&mut parsed.hints.read_only, v, a.span, "read_only")?;
                }
                ArgKind::Hint(HintKind::Destructive, v) => {
                    set_once(&mut parsed.hints.destructive, v, a.span, "destructive")?;
                }
                ArgKind::Hint(HintKind::Idempotent, v) => {
                    set_once(&mut parsed.hints.idempotent, v, a.span, "idempotent")?;
                }
                ArgKind::Hint(HintKind::OpenWorld, v) => {
                    set_once(&mut parsed.hints.open_world, v, a.span, "open_world")?;
                }
                ArgKind::SchemaExtend(s) => {
                    validate_schema_extend(&s)?;
                    set_once(&mut parsed.schema_extend, s, a.span, "schema_extend")?;
                }
                ArgKind::Icon(icon) => parsed.icons.push(icon),
                ArgKind::Meta(entries) => parsed.meta.extend(entries),
                ArgKind::OutputSchema(ty) => {
                    set_once(&mut parsed.output_schema, ty, a.span, "output_schema")?;
                }
                ArgKind::Size(size) => set_once(&mut parsed.size, size, a.span, "size")?,
                ArgKind::Audience(aud) => {
                    if seen_audience {
                        return Err(syn::Error::new(a.span, "duplicate `audience` argument"));
                    }
                    seen_audience = true;
                    parsed.audience = aud;
                }
                ArgKind::Priority(p) => set_once(&mut parsed.priority, p, a.span, "priority")?,
                ArgKind::Ui(uri) => {
                    set_once(
                        &mut parsed.ui,
                        UiToolSpec {
                            resource_uri: Some(uri),
                            visibility: Vec::new(),
                        },
                        a.span,
                        "ui",
                    )?;
                }
                ArgKind::Visibility(visibility) => {
                    set_once(
                        &mut parsed.visibility,
                        (visibility, a.span),
                        a.span,
                        "visibility",
                    )?;
                }
                // Unreachable: the gate above rejects unknown keys.
                ArgKind::Unknown(_) => {}
            }
        }
        // A deferred start needs a task to start: the tool has to be one that
        // can run as a task.
        if let Some(span) = parsed.defer_task
            && !matches!(
                parsed.task_support,
                Some(TaskSupportKind::Optional | TaskSupportKind::Required)
            )
        {
            return Err(syn::Error::new(
                span,
                "`defer_task` requires `task` or `task = \"required\"` on the same #[tool]",
            ));
        }
        if let Some((visibility, _span)) = parsed.visibility.take() {
            match &mut parsed.ui {
                Some(ui) => ui.visibility = visibility,
                None => {
                    parsed.ui = Some(UiToolSpec {
                        resource_uri: None,
                        visibility,
                    });
                }
            }
        }
        Ok(parsed)
    }
}

fn ui_arg(meta: &Meta) -> syn::Result<LitStr> {
    let uri = name_value_lit(meta, "ui")?;
    if !uri.value().starts_with("ui://") {
        return Err(syn::Error::new(
            uri.span(),
            "an Apps tool URI must start with `ui://`",
        ));
    }
    Ok(uri)
}

fn visibility_arg(meta: &Meta) -> syn::Result<Vec<ToolVisibilityKind>> {
    struct Value {
        value: String,
        span: Span,
    }
    impl Parse for Value {
        fn parse(input: ParseStream) -> syn::Result<Self> {
            if input.peek(LitStr) {
                let lit: LitStr = input.parse()?;
                return Ok(Self {
                    value: lit.value(),
                    span: lit.span(),
                });
            }
            if input.peek(Ident) {
                let ident: Ident = input.parse()?;
                return Ok(Self {
                    value: ident.to_string(),
                    span: ident.span(),
                });
            }
            Err(input.error("visibility is `app`, `model`, or a list of them"))
        }
    }

    let values = match meta {
        Meta::List(list) => {
            list.parse_args_with(Punctuated::<Value, Token![,]>::parse_terminated)?
        }
        Meta::NameValue(nv) => match &nv.value {
            Expr::Lit(ExprLit {
                lit: Lit::Str(lit), ..
            }) => Punctuated::from_iter([Value {
                value: lit.value(),
                span: lit.span(),
            }]),
            _ => {
                return Err(syn::Error::new(
                    meta.span(),
                    "expected `visibility(app)`, `visibility(model, app)`, or `visibility = \"app\"`",
                ));
            }
        },
        _ => {
            return Err(syn::Error::new(
                meta.span(),
                "expected `visibility(app)`, `visibility(model, app)`, or `visibility = \"app\"`",
            ));
        }
    };
    if values.is_empty() {
        return Err(syn::Error::new(meta.span(), "visibility is empty"));
    }
    let mut seen = Vec::with_capacity(values.len());
    for value in values {
        let visibility = ToolVisibilityKind::parse(&value.value)
            .ok_or_else(|| syn::Error::new(value.span, "visibility is `app` or `model`"))?;
        if seen.contains(&visibility) {
            return Err(syn::Error::new(
                value.span,
                "duplicate `visibility` audience",
            ));
        }
        seen.push(visibility);
    }
    Ok(seen)
}

/// Whether `attr` is the helper attribute `name`, however it is spelled:
/// `#[tool]`, `#[turbomcp::tool]`, through a renamed dependency
/// (`#[sdk::tool]`) or a `use` alias (`use turbomcp as mcp;`, then
/// `#[mcp::tool]`), which no path list could foresee. Only the last segment
/// counts: inside a `#[server]` impl these names are the markers, and
/// matching the bare identifier alone let the qualified spellings through
/// as plain methods that registered nothing.
pub(super) fn attr_named(attr: &Attribute, name: &str) -> bool {
    let segs = &attr.path().segments;
    match segs.len() {
        1 => segs[0].ident == name,
        2 => {
            let first = segs[0].ident.to_string();
            !matches!(
                first.as_str(),
                "serde" | "schemars" | "tokio" | "tracing" | "clippy" | "rustfmt" | "core" | "std"
            ) && segs[1].ident == name
        }
        3 => {
            let first = &segs[0].ident;
            first == "turbomcp" && segs[1].ident == "prelude" && segs[2].ident == name
        }
        _ => false,
    }
}

pub(super) const MARKERS: [&str; 6] = [
    "tool",
    "prompt",
    "resource",
    "completion",
    "on_initialize",
    "on_cancelled",
];

/// Find and remove a `#[tool]` / `#[prompt]` / `#[resource(...)]` / `#[completion]`
/// marker from a method's attributes, returning its parsed form (and `None` for
/// plain methods).
pub(super) fn take_marker(attrs: &mut Vec<Attribute>) -> syn::Result<Option<Marker>> {
    let is_marker = |a: &Attribute| MARKERS.iter().any(|m| attr_named(a, m));
    let Some(pos) = attrs.iter().position(is_marker) else {
        return Ok(None);
    };
    let attr = attrs.remove(pos);
    // One method is one component. A second marker used to be left on the
    // method, where it did nothing: `#[tool] #[prompt]` registered a tool.
    if let Some(extra) = attrs.iter().find(|a| is_marker(a)) {
        return Err(syn::Error::new(
            extra.span(),
            "a method takes one of #[tool], #[resource], #[prompt], #[completion], \
             #[on_initialize] or #[on_cancelled], not several",
        ));
    }
    let doc = doc_comment(attrs);
    for (name, marker) in [
        ("completion", Marker::Completion),
        ("on_initialize", Marker::Hook(Hook::Initialize)),
        ("on_cancelled", Marker::Hook(Hook::Cancelled)),
    ] {
        if attr_named(&attr, name) {
            if !matches!(attr.meta, Meta::Path(_)) {
                return Err(syn::Error::new(
                    attr.span(),
                    format!("#[{name}] takes no arguments"),
                ));
            }
            return Ok(Some(marker));
        }
    }
    let marker = if attr_named(&attr, "tool") {
        MarkerKind::Tool
    } else if attr_named(&attr, "prompt") {
        MarkerKind::Prompt
    } else {
        MarkerKind::Resource
    };
    let mut args = MarkerArgs::parse(&attr, marker)?;
    if let Some(ui) = &args.ui
        && args.meta.iter().any(|(key, _)| key.value() == "ui")
    {
        return Err(syn::Error::new(
            ui.resource_uri.span(),
            "use either `ui = \"ui://…\"` or `meta(\"ui\" = …)`, not both",
        ));
    }
    let kind = match marker {
        MarkerKind::Tool => HandlerKind::Tool,
        MarkerKind::Prompt => HandlerKind::Prompt,
        // On `#[resource]` the bare string is the URI, and it is required.
        MarkerKind::Resource => {
            let uri = args.positional.take().ok_or_else(|| {
                syn::Error::new(
                    attr.span(),
                    "#[resource(\"uri\")] requires a string URI argument",
                )
            })?;
            HandlerKind::Resource {
                uri: uri.value(),
                span: uri.span(),
            }
        }
    };
    // Elsewhere the bare string is the description shorthand; an explicit
    // `description = "…"` wins over it, and both win over the doc comment.
    let desc = args
        .desc
        .take()
        .map(|e| Desc::Explicit(Box::new(e)))
        .or_else(|| {
            args.positional.as_ref().map(|lit| {
                Desc::Explicit(Box::new(Expr::Lit(ExprLit {
                    attrs: Vec::new(),
                    lit: Lit::Str(lit.clone()),
                })))
            })
        })
        .or(doc);
    Ok(Some(Marker::Handler {
        kind,
        desc,
        args: Box::new(args),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_meta_prefix_matches_core_rules_plus_turbomcp() {
        for reserved in [
            "io.modelcontextprotocol/protocolVersion",
            "IO.ModelContextProtocol/x",
            "com.modelcontextprotocol.sub/x",
            "modelcontextprotocol.io/x",
            "modelcontextprotocol.dev/x",
            "io.mcp/foo",
            "org.mcp/foo",
            "api.mcp.org/foo",
            "mcp.io/foo",
            "io.turbomcp/tags",
            "io.turbomcp.internal/x",
            "turbomcp.org/x",
            "sub.turbomcp.org/x",
        ] {
            assert!(
                is_reserved_meta_prefix(reserved),
                "expected reserved: {reserved}"
            );
        }
        for allowed in [
            "plain",
            "com.example/ui",
            "org.example/mcp",
            "my-mcp.example.com/x",
            "com.example.turbomcp/x",
            "turbomcp.dev/x",
        ] {
            assert!(
                !is_reserved_meta_prefix(allowed),
                "expected allowed: {allowed}"
            );
        }
    }

    #[test]
    fn priority_arg_accepts_unsuffixed_and_f64_suffixed_literals() {
        for src in [
            "priority = 0",
            "priority = 1",
            "priority = 0.0",
            "priority = 0.5",
            "priority = 0.5_f64",
            "priority = 1.0f64",
        ] {
            let meta: Meta = syn::parse_str(src).unwrap();
            assert!(priority_arg(&meta).is_ok(), "{src}");
        }
        for bad in [
            "priority = -0.1",
            "priority = 1.1",
            "priority = 0.5_f32",
            "priority = \"high\"",
        ] {
            let meta: Meta = syn::parse_str(bad).unwrap();
            assert!(priority_arg(&meta).is_err(), "{bad}");
        }
    }
}
