use super::*;

// ---- handler model -----------------------------------------------------------

pub(super) enum HandlerKind {
    Tool,
    Prompt,
    Resource { uri: String, span: Span },
}

pub(super) struct ArgParam {
    pub(super) ident: Ident,
    pub(super) ty: Type,
    pub(super) description: Option<String>,
    pub(super) is_header: bool,
    pub(super) is_option: bool,
}

pub(super) enum Slot {
    Ctx,
    Arg(usize),
    /// The `Params<T>` holding the whole input, bound as `__tmcp_whole`.
    Params,
}

pub(super) struct Handler {
    pub(super) kind: HandlerKind,
    pub(super) method: Ident,
    /// `#[cfg(...)]` attributes copied from the handler method so generated
    /// structs, helpers, list pushes, lookup arms, and dispatch arms track it.
    pub(super) cfgs: Vec<Attribute>,
    /// `name = "…"` from the marker: the name this handler answers to on the
    /// wire. `None` means the Rust method name. Decoupled on purpose — the
    /// wire name is a public contract, and welding it to a Rust identifier
    /// makes an internal rename a breaking change for clients (and rules out
    /// names that aren't valid identifiers, like `search.web`).
    pub(super) wire_name: Option<LitStr>,
    pub(super) description: Option<Desc>,
    pub(super) args: Vec<ArgParam>,
    /// Ordered call sites (skipping the receiver) so the call can be rebuilt.
    pub(super) slots: Vec<Slot>,
    /// The declared return type (`None` for `-> ()`), used to detect a
    /// `Json<T>` result and generate the tool's `outputSchema`.
    pub(super) ret_ty: Option<Type>,
    /// `#[tool(task)]` / `#[tool(task = "optional" | "required" | "forbidden")]`.
    pub(super) task_support: Option<TaskSupportKind>,
    /// `#[tool(task, defer_task)]`: the handler starts the task itself.
    pub(super) defer_task: bool,
    /// `#[tool(boxed)]`: wrap the handler future in `Box::pin(async move { ... })`.
    pub(super) boxed: bool,
    /// `scopes(…)`: OAuth scopes the caller must hold (tools, resources, prompts).
    pub(super) scopes: Vec<String>,
    /// `tags(…)`: categorization for catalog policy, carried in the
    /// component's `_meta`. All three kinds.
    pub(super) tags: Vec<String>,
    /// `title = …`: human-facing display name (all three kinds).
    pub(super) title: Option<Expr>,
    /// `#[resource(mime_type = …)]`: the MIME type of what this resource
    /// serves, when it is known statically. Resources only.
    pub(super) mime_type: Option<Expr>,
    /// `#[tool(read_only, …)]` behavior hints → `ToolAnnotations`. Tools only.
    pub(super) hints: ToolHints,
    /// `#[tool(schema_extend = "{…}")]`: extra top-level JSON Schema keywords
    /// merged into the generated `inputSchema`. Tools only.
    pub(super) schema_extend: Option<LitStr>,
    /// `Params<T>`: `T`, the handler's whole input. Tools and prompts.
    pub(super) params: Option<Type>,
    /// `icon(…)`, each a parsed [`IconSpec`]. All three kinds.
    pub(super) icons: Vec<IconSpec>,
    /// `meta("key" = …)`. All three kinds.
    pub(super) meta: Vec<(LitStr, TokenStream)>,
    /// `#[tool(output_schema = T)]`: `T`'s schema as the tool's
    /// `outputSchema`, for a tool returning a `CallToolResult`.
    pub(super) output_schema: Option<Type>,
    /// `#[resource(size = N)]`, fixed resources only.
    pub(super) size: Option<Expr>,
    /// `#[resource(audience(…), priority = …)]` → its `Annotations`.
    pub(super) audience: Vec<RoleKind>,
    pub(super) priority: Option<Expr>,
    /// `#[tool(ui = "ui://…", visibility(…))]` → `_meta.ui`.
    pub(super) ui: Option<UiToolSpec>,
}

impl Handler {
    /// Where a mismatch between the handler's return value and its result
    /// is reported: the return type, or the method name when there is none.
    pub(super) fn ret_span(&self) -> Span {
        self.ret_ty
            .as_ref()
            .map_or_else(|| self.method.span(), Spanned::span)
    }

    /// Apply the marker's arguments. Keys that don't belong to this handler's
    /// kind were already rejected at parse time, so they are simply absent.
    pub(super) fn apply(&mut self, args: MarkerArgs) {
        self.wire_name = args.name;
        self.title = args.title;
        self.mime_type = args.mime_type;
        self.task_support = args.task_support;
        self.defer_task = args.defer_task.is_some();
        self.boxed = args.boxed.is_some();
        self.scopes = args.scopes;
        self.tags = args.tags;
        self.hints = args.hints;
        self.schema_extend = args.schema_extend;
        self.icons = args.icons;
        self.meta = args.meta;
        self.output_schema = args.output_schema;
        self.size = args.size;
        self.audience = args.audience;
        self.priority = args.priority;
        self.ui = args.ui;
    }

    /// Metadata that contradicts the handler: an `output_schema` beside a
    /// `Json<T>` return (whose schema already is the output schema), a
    /// `size` on a template (it describes many resources).
    pub(super) fn validate_metadata(&self) -> syn::Result<()> {
        if let Some(explicit) = &self.output_schema
            && self.ret_ty.as_ref().and_then(json_output_inner).is_some()
        {
            return Err(syn::Error::new_spanned(
                explicit,
                "this tool returns `Json<T>`, whose schema is already its `outputSchema`; \
                 drop `output_schema`",
            ));
        }
        if let (Some(size), HandlerKind::Resource { uri, .. }) = (&self.size, &self.kind)
            && uri.contains('{')
        {
            return Err(syn::Error::new_spanned(
                size,
                "`size` describes one resource; a URI template stands for many",
            ));
        }
        Ok(())
    }

    /// `.with_icon(…)` per icon and `.with_meta_entry(…)` per `meta` entry:
    /// every component kind has both builders.
    pub(super) fn icons_and_meta(&self, facade: &TokenStream) -> TokenStream {
        let icons = self.icons.iter().map(|i| {
            let expr = i.to_tokens_with(facade);
            quote!(.with_icon(#expr))
        });
        let meta = self
            .meta
            .iter()
            .map(|(k, v)| quote!(.with_meta_entry(#k, #facade::__macros::serde_json::json!(#v))));
        quote!(#(#icons)* #(#meta)*)
    }

    /// `.with_meta_entry(TAGS, [...])`, or nothing when this handler declared no
    /// tags — an empty array in `_meta` would be a lie a filter has to special-case.
    pub(super) fn tags_meta(&self, facade: &TokenStream) -> Option<TokenStream> {
        string_meta(&self.tags, quote!(#facade::__macros::TAGS_META_KEY), facade)
    }

    /// `.with_meta_entry(SCOPES, [...])` for `#[tool(scopes(…))]`.
    ///
    /// The requirement is enforced in the call arm regardless; publishing it
    /// here is what lets a catalog policy filter `tools/list` by it, and what
    /// carries it across a mount.
    pub(super) fn scopes_meta(&self, facade: &TokenStream) -> Option<TokenStream> {
        string_meta(
            &self.scopes,
            quote!(#facade::__macros::SCOPES_META_KEY),
            facade,
        )
    }

    /// The name this handler answers to on the wire.
    ///
    /// Defaults to the Rust method name with any raw-identifier prefix removed:
    /// `#[tool] async fn r#type` is a tool named `type`, not `r#type` (which
    /// isn't a name the spec permits).
    pub(super) fn wire_name(&self) -> String {
        self.wire_name
            .as_ref()
            .map_or_else(|| self.method.unraw().to_string(), LitStr::value)
    }

    /// The span to blame for a wire-name problem: the literal when the name was
    /// given explicitly, the method identifier when it was derived.
    pub(super) fn wire_name_span(&self) -> Span {
        self.wire_name
            .as_ref()
            .map_or_else(|| self.method.span(), LitStr::span)
    }

    /// This resource's URI. Panics on any other kind — callers filter first.
    pub(super) fn resource_uri(&self) -> String {
        match &self.kind {
            HandlerKind::Resource { uri, .. } => uri.clone(),
            _ => unreachable!("resource_uri on a non-resource handler"),
        }
    }

    pub(super) fn parse(
        f: &ImplItemFn,
        description: Option<Desc>,
        kind: HandlerKind,
    ) -> syn::Result<Self> {
        if f.sig.asyncness.is_none() {
            return Err(syn::Error::new(
                f.sig.span(),
                "handler methods must be `async`",
            ));
        }
        if super::chooses_types(&f.sig.generics) {
            return Err(syn::Error::new_spanned(
                &f.sig.generics,
                "handler methods may not declare their own generic parameters \
                 (put generics on the `#[server] impl<…>` block instead)",
            ));
        }
        let cfgs: Vec<Attribute> = f
            .attrs
            .iter()
            .filter(|a| a.path().is_ident("cfg"))
            .cloned()
            .collect();
        let mut has_receiver = false;
        let mut args = Vec::new();
        let mut slots = Vec::new();
        let mut params: Option<Type> = None;
        let mut seen_headers: std::collections::HashSet<String> = std::collections::HashSet::new();
        let expected = match &kind {
            HandlerKind::Tool => ("#[tool]", "CallToolContext"),
            HandlerKind::Prompt => ("#[prompt]", "GetPromptContext"),
            HandlerKind::Resource { .. } => ("#[resource]", "ReadResourceContext"),
        };
        for input in &f.sig.inputs {
            match input {
                FnArg::Receiver(r) => {
                    check_receiver(r)?;
                    has_receiver = true;
                }
                FnArg::Typed(pt) => {
                    if check_context(&pt.ty, expected)? {
                        if slots.iter().any(|s| matches!(s, Slot::Ctx)) {
                            return Err(syn::Error::new(
                                pt.ty.span(),
                                "a handler takes its context once",
                            ));
                        }
                        if let Some(hdr) = pt.attrs.iter().find(|a| attr_named(a, "mcp_header")) {
                            return Err(syn::Error::new(
                                hdr.span(),
                                "#[mcp_header] applies to a tool's input parameter, not its context",
                            ));
                        }
                        slots.push(Slot::Ctx);
                        continue;
                    }
                    if let Some(inner) = params_inner(&pt.ty) {
                        if matches!(kind, HandlerKind::Resource { .. }) {
                            return Err(syn::Error::new_spanned(
                                &pt.ty,
                                "a #[resource] binds its URI template's variables; `Params<T>` \
                                 is for tools and prompts",
                            ));
                        }
                        if let Some(hdr) = pt.attrs.iter().find(|a| attr_named(a, "mcp_header")) {
                            return Err(syn::Error::new(
                                hdr.span(),
                                "#[mcp_header] applies to an individual primitive tool parameter, not `Params<T>`",
                            ));
                        }
                        if params.is_some() || !args.is_empty() {
                            return Err(syn::Error::new_spanned(
                                &pt.ty,
                                "`Params<T>` is the handler's whole input: take it alone \
                                 (beside an optional context)",
                            ));
                        }
                        params = Some(inner.clone());
                        slots.push(Slot::Params);
                        continue;
                    }
                    if params.is_some() {
                        return Err(syn::Error::new_spanned(
                            &pt.ty,
                            "`Params<T>` is the handler's whole input: put this field in `T`",
                        ));
                    }
                    if let Some(instead) = owned_advice(&pt.ty) {
                        return Err(syn::Error::new_spanned(
                            &pt.ty,
                            format!(
                                "a handler's arguments are decoded from the request into values \
                                 it owns, so they can't borrow: {instead}"
                            ),
                        ));
                    }
                    let Pat::Ident(pi) = &*pt.pat else {
                        return Err(syn::Error::new(
                            pt.pat.span(),
                            "handler arguments are plain identifiers (destructure a `Params<T>` \
                             if you want a pattern)",
                        ));
                    };
                    let description = param_description(&pt.attrs)?;
                    let header_attr = pt.attrs.iter().find(|a| attr_named(a, "mcp_header"));
                    let is_header = header_attr.is_some();
                    if let Some(hdr) = header_attr {
                        if !matches!(kind, HandlerKind::Tool) {
                            return Err(syn::Error::new(
                                hdr.span(),
                                "#[mcp_header] is only valid on #[tool] parameters",
                            ));
                        }
                        if !matches!(hdr.meta, Meta::Path(_)) {
                            return Err(syn::Error::new(
                                hdr.span(),
                                "#[mcp_header] takes no arguments",
                            ));
                        }
                        let lower = pi.ident.unraw().to_string().to_ascii_lowercase();
                        if !seen_headers.insert(lower) {
                            return Err(syn::Error::new(
                                pi.ident.span(),
                                "two #[mcp_header] parameters collide case-insensitively on HTTP header names",
                            ));
                        }
                    }
                    let is_option = type_is_option(&pt.ty);
                    slots.push(Slot::Arg(args.len()));
                    args.push(ArgParam {
                        ident: pi.ident.clone(),
                        ty: (*pt.ty).clone(),
                        description,
                        is_header,
                        is_option,
                    });
                }
            }
        }
        if !has_receiver {
            return Err(syn::Error::new(
                f.sig.span(),
                "handler methods must take `&self`",
            ));
        }

        if let HandlerKind::Resource { uri, span } = &kind {
            let vars = template_vars(uri).map_err(|e| {
                syn::Error::new(*span, format!("invalid URI template `{uri}`: {e}"))
            })?;
            if vars.is_empty() && !args.is_empty() {
                return Err(syn::Error::new(
                    f.sig.span(),
                    "a fixed-URI #[resource] takes only `&self` and an optional context; \
                     use a URI template (e.g. `#[resource(\"file://{path}\")]`) to accept args",
                ));
            }
            // Every handler argument must name a template variable, and one the
            // URI may leave out must be able to say so.
            for a in &args {
                let name = a.ident.unraw().to_string();
                let Some(var) = vars.iter().find(|v| v.name == name) else {
                    return Err(syn::Error::new(
                        a.ident.span(),
                        format!(
                            "resource argument `{name}` does not match any variable in the URI template `{uri}`"
                        ),
                    ));
                };
                if !var.required && !a.is_option {
                    return Err(syn::Error::new(
                        a.ident.span(),
                        format!(
                            "`{name}` is optional in the URI template `{uri}` (a URI may leave \
                             it out), so take it as an `Option<…>`"
                        ),
                    ));
                }
            }
        }

        let ret_ty = match &f.sig.output {
            syn::ReturnType::Type(_, ty) => Some((**ty).clone()),
            syn::ReturnType::Default => None,
        };

        Ok(Self {
            kind,
            method: f.sig.ident.clone(),
            cfgs,
            wire_name: None,
            description,
            args,
            slots,
            ret_ty,
            task_support: None,
            defer_task: false,
            boxed: false,
            scopes: Vec::new(),
            tags: Vec::new(),
            title: None,
            mime_type: None,
            hints: ToolHints::default(),
            schema_extend: None,
            params,
            icons: Vec::new(),
            meta: Vec::new(),
            output_schema: None,
            size: None,
            audience: Vec::new(),
            priority: None,
            ui: None,
        })
    }

    /// Reconstruct the call argument list mapping `Ctx` → `ctx` and `Arg(i)` to
    /// the given per-argument expression (e.g. `__args.name` or a local).
    pub(super) fn call_args(
        &self,
        facade: &TokenStream,
        arg_expr: impl Fn(&ArgParam) -> TokenStream,
    ) -> Vec<TokenStream> {
        self.slots
            .iter()
            .map(|slot| match slot {
                Slot::Ctx => quote!(__tmcp_ctx),
                Slot::Arg(i) => arg_expr(&self.args[*i]),
                Slot::Params => quote!(#facade::Params(__tmcp_whole)),
            })
            .collect()
    }
}

/// What to take in place of a borrowed argument type, or `None` when `ty`
/// borrows nothing: `&str` is `String`, `&[T]` is `Vec<T>`, `&T` is `T`,
/// and a type with a lifetime argument (`Cow<'_, str>`) needs one without.
fn owned_advice(ty: &Type) -> Option<String> {
    fn borrows(ty: &Type) -> bool {
        match ty {
            Type::Reference(_) => true,
            Type::Path(p) => p.path.segments.iter().any(|seg| match &seg.arguments {
                syn::PathArguments::AngleBracketed(args) => args.args.iter().any(|a| match a {
                    syn::GenericArgument::Lifetime(l) => l.ident != "static",
                    syn::GenericArgument::Type(t) => borrows(t),
                    _ => false,
                }),
                _ => false,
            }),
            Type::Array(a) => borrows(&a.elem),
            Type::Slice(s) => borrows(&s.elem),
            Type::Tuple(t) => t.elems.iter().any(borrows),
            Type::Paren(p) => borrows(&p.elem),
            Type::Group(g) => borrows(&g.elem),
            _ => false,
        }
    }
    if !borrows(ty) {
        return None;
    }
    let Type::Reference(r) = ty else {
        return Some("take a type with no lifetime argument instead".into());
    };
    let owned = match &*r.elem {
        Type::Path(p) if p.path.is_ident("str") => "String".into(),
        Type::Slice(s) => format!("Vec<{}>", s.elem.to_token_stream()),
        elem => elem.to_token_stream().to_string(),
    };
    Some(format!("take `{owned}` instead"))
}
