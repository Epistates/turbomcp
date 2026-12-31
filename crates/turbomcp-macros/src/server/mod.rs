//! Expansion of `#[server]`.
//!
//! The driver parses the annotated `impl` block, classifies each method by its
//! `#[tool]` / `#[resource]` / `#[prompt]` marker, and emits:
//! - the user's `impl` block, cleaned of the marker/parameter helper attributes;
//! - `impl McpServerCore` (from the `name`/`version` args), whose `register`
//!   registers the capabilities found, so every `into_server()` has them;
//! - one capability trait impl per kind present (`WithTools`, `WithResources`,
//!   `WithPrompts`) — so advertised capabilities are derived from what's written;
//! - per-tool argument structs (deriving `Deserialize` + `JsonSchema`) that back
//!   compile-time schema generation and pre-call validation;
//! - inherent `into_server()` (the trait method, without the import) and
//!   `run_stdio()` entry points.
//!
//! All generated paths are rooted at `::turbomcp` so the macro works from any
//! downstream crate.

use proc_macro2::{Span, TokenStream};
use quote::{ToTokens, format_ident, quote, quote_spanned};
use syn::ext::IdentExt as _;
use syn::parse::{Parse, ParseStream, Parser};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{
    Attribute, Expr, ExprLit, FnArg, Ident, ImplItem, ImplItemFn, ItemImpl, Lit, LitStr, Meta, Pat,
    Token, Type, parse2,
};

/// The resolved path to the `turbomcp` facade crate (from `#[server(crate = ...)]`
/// or `proc_macro_crate::crate_name("turbomcp")`).
struct Facade {
    path: TokenStream,
    path_str: String,
}

impl Facade {
    fn from_args(crate_path: Option<&syn::Path>) -> syn::Result<Self> {
        if let Some(p) = crate_path {
            let path_str = p.to_token_stream().to_string().replace(' ', "");
            Ok(Self {
                path: p.to_token_stream(),
                path_str,
            })
        } else {
            let (path, path_str) = crate::default_facade()
                .map_err(|message| syn::Error::new(Span::call_site(), message))?;
            Ok(Self { path, path_str })
        }
    }
}

/// Entry point called by the `#[proc_macro_attribute]` shim.
pub(crate) fn expand(attr: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
    let args = ServerArgs::parse(attr)?;
    let mut block: ItemImpl = parse2(item)?;
    if let Some((trait_path, _)) = &block.trait_ {
        return Err(syn::Error::new_spanned(
            trait_path,
            "#[server] applies to an inherent `impl` block, not a trait impl",
        ));
    }
    let facade = Facade::from_args(args.crate_path.as_ref())?;
    let self_ty = (*block.self_ty).clone();
    let generics = block.generics.clone();
    let target = Target {
        ty: &self_ty,
        generics: &generics,
        facade: &facade,
    };

    // Classify methods and collect handler models. Clean the marker attributes
    // off the methods in place so the re-emitted impl compiles.
    let mut tools = Vec::new();
    let mut resources = Vec::new();
    let mut prompts = Vec::new();
    let mut completion: Option<CompletionHandler> = None;
    let mut hooks = Hooks::default();

    for item in &mut block.items {
        let ImplItem::Fn(f) = item else { continue };
        let Some(kind) = take_marker(&mut f.attrs)? else {
            continue;
        };
        match kind {
            Marker::Handler { kind, desc, args } => {
                let mut h = Handler::parse(f, desc, kind)?;
                h.apply(*args);
                h.validate_metadata()?;
                match &h.kind {
                    HandlerKind::Tool => tools.push(h),
                    HandlerKind::Prompt => prompts.push(h),
                    HandlerKind::Resource { .. } => resources.push(h),
                }
            }
            Marker::Completion => {
                if completion.is_some() {
                    return Err(syn::Error::new(
                        f.sig.span(),
                        "a #[server] may declare at most one #[completion] handler",
                    ));
                }
                completion = Some(CompletionHandler::parse(f)?);
            }
            Marker::Hook(hook) => hooks.add(hook, f)?,
        }
        // Strip per-parameter helper attributes from the re-emitted method.
        strip_param_attrs(f);
    }

    // The wire name is what clients call; the spec constrains it, and dispatch
    // matches on it — so an out-of-spec or shadowed name is a compile error.
    for t in &tools {
        validate_tool_name(&t.wire_name(), t.wire_name_span())?;
    }
    let mut overlaps = reject_duplicates(&tools, |h| h.wire_name(), "tool name", NAME_REMEDY)?;
    overlaps.extend(reject_duplicates(
        &prompts,
        |h| h.wire_name(),
        "prompt name",
        NAME_REMEDY,
    )?);
    overlaps.extend(reject_duplicates(
        &resources,
        Handler::resource_uri,
        "resource URI",
        "give each resource a distinct URI",
    )?);

    let tools_impl = (!tools.is_empty()).then(|| gen_tools_impl(&target, &tools));
    let resources_impl = (!resources.is_empty()).then(|| gen_resources_impl(&target, &resources));
    let prompts_impl = (!prompts.is_empty()).then(|| gen_prompts_impl(&target, &prompts));
    let completions_impl = completion
        .as_ref()
        .map(|c| gen_completions_impl(&target, c));

    let mut registrations = TokenStream::new();
    registrations.extend(register_capability(
        &tools,
        quote!(router = router.with_tools();),
    ));
    registrations.extend(register_capability(
        &resources,
        quote!(router = router.with_resources();),
    ));
    registrations.extend(register_capability(
        &prompts,
        quote!(router = router.with_prompts();),
    ));
    if let Some(c) = completion.as_ref() {
        let cfgs = &c.cfgs;
        registrations.extend(quote!(#(#cfgs)* { router = router.with_completions(); }));
    }
    let core_impl = gen_core_impl(&target, &args, &registrations, &hooks)?;
    let entry_head = target.head(None);
    let facade_path = target.facade();

    let entry_impl = quote! {
        #entry_head {
            /// Build a configurable server with this type's capabilities
            /// registered. The same as `IntoServerBuilder::into_server`,
            /// here so it needs no import.
            pub fn into_server(self) -> #facade_path::ServerBuilder<Self> {
                #facade_path::ServerBuilder::new(self)
            }

            /// Serve over stdio until the peer closes stdin.
            ///
            /// Dual-stack by default: the connection is wrapped in a
            /// `LegacySessionAdapter`, so both stateless `2026-07-28` clients
            /// and stateful `2025-11-25` (`initialize`-handshake) clients are
            /// served.
            ///
            /// Needs a builder setting or middleware?
            /// `into_server()…serve(stdio())` serves the same way.
            pub async fn run_stdio(self) -> ::core::result::Result<(), #facade_path::ProtocolError> {
                self.into_server().serve(#facade_path::stdio()).await
            }
        }
    };

    let generated = quote! {
        #overlaps
        #core_impl
        #tools_impl
        #resources_impl
        #prompts_impl
        #completions_impl
        #entry_impl
    };
    Ok(quote! { #block #generated })
}

/// The type a `#[server]` impl is for, with the impl's generics: every
/// generated impl repeats them, so `impl<S: Store> App<S>` serves as well
/// as a concrete type.
struct Target<'a> {
    ty: &'a Type,
    generics: &'a syn::Generics,
    facade: &'a Facade,
}

impl Target<'_> {
    fn facade(&self) -> &TokenStream {
        &self.facade.path
    }

    fn is_generic(&self) -> bool {
        !self.generics.params.is_empty()
    }

    /// `impl<…> Trait for Ty<…> where …` (or the inherent `impl<…> Ty<…>`).
    fn head(&self, trait_path: Option<TokenStream>) -> TokenStream {
        let (impl_generics, _, where_clause) = self.generics.split_for_impl();
        let ty = self.ty;
        match trait_path {
            Some(t) => quote!(impl #impl_generics #t for #ty #where_clause),
            None => quote!(impl #impl_generics #ty #where_clause),
        }
    }
}

const NAME_REMEDY: &str = "rename one, or give it a distinct `name = \"…\"`";

/// Emit `register` unconditionally if any handler has no `#[cfg]`, or gated on
/// the disjunction of each handler's `#[cfg]` conjunction when every handler of
/// that kind is conditionally compiled — so a server with all routes of a kind
/// compiled out does not advertise an empty capability.
fn register_capability(handlers: &[Handler], register: TokenStream) -> TokenStream {
    if handlers.is_empty() {
        return TokenStream::new();
    }
    if handlers.iter().any(|h| h.cfgs.is_empty()) {
        return register;
    }
    let clauses: Vec<TokenStream> = handlers
        .iter()
        .map(|h| {
            let preds: Vec<TokenStream> = h
                .cfgs
                .iter()
                .map(|attr| match &attr.meta {
                    syn::Meta::List(list) => list.tokens.clone(),
                    other => other.to_token_stream(),
                })
                .collect();
            if preds.len() == 1 {
                preds[0].clone()
            } else {
                quote!(all(#(#preds),*))
            }
        })
        .collect();
    if clauses.len() == 1 {
        let only = &clauses[0];
        quote!(#[cfg(#only)] { #register })
    } else {
        quote!(#[cfg(any(#(#clauses),*))] { #register })
    }
}

/// Reject two handlers claiming one wire identity — dispatch matches on it, so
/// the second could never run. Tools and prompts are keyed by wire name (they
/// are separate namespaces, hence one call per kind); resources by URI.
///
/// Two handlers may share a key only under `#[cfg(...)]` predicates that are
/// never true together (`unix` and `windows`, say). The macro can't evaluate
/// a predicate, so two that differ are left to the compiler: the returned
/// items are a `compile_error!` for each such pair, gated on both predicates
/// at once, so a build in which both handlers exist fails, and one in which
/// they exclude each other doesn't.
fn reject_duplicates(
    handlers: &[Handler],
    key: impl Fn(&Handler) -> String,
    what: &str,
    remedy: &str,
) -> syn::Result<TokenStream> {
    let message = |k: &str, first: &Ident| {
        format!(
            "two handlers claim the {what} `{k}`; it is already claimed by \
             the method `{first}`. Dispatch matches on it, so the second \
             would never run — {remedy}."
        )
    };
    // The predicate of each `#[cfg(...)]`: one handler is present when all of
    // its own hold.
    let predicates = |h: &Handler| -> Vec<TokenStream> {
        h.cfgs
            .iter()
            .map(|attr| match &attr.meta {
                syn::Meta::List(list) => list.tokens.clone(),
                other => other.to_token_stream(),
            })
            .collect()
    };
    let mut checks = TokenStream::new();
    for (i, later) in handlers.iter().enumerate() {
        let k = key(later);
        for earlier in handlers[..i].iter().filter(|h| key(h) == k) {
            let (a, b) = (predicates(earlier), predicates(later));
            let same = a
                .iter()
                .map(ToString::to_string)
                .eq(b.iter().map(ToString::to_string));
            if same {
                return Err(syn::Error::new(
                    later.method.span(),
                    message(&k, &earlier.method),
                ));
            }
            let msg = message(&k, &earlier.method);
            checks.extend(quote::quote_spanned! {later.method.span()=>
                #[cfg(all(#(#a,)* #(#b),*))]
                ::core::compile_error!(#msg);
            });
        }
    }
    Ok(checks)
}

/// Check a tool's wire name against the spec's naming rules (`server/tools`,
/// identical in `2025-11-25` and the draft): 1–128 characters drawn from ASCII
/// letters, digits, `_`, `-`, and `.`.
///
/// The spec states these as SHOULDs, but they are enforced here. Clients apply
/// their own name patterns and reject or mangle what falls outside this set, and
/// a compile error is a far better place to discover that than a production
/// `tools/call`. A server that genuinely must use another name can implement
/// [`WithTools`](turbomcp::WithTools) by hand.
fn validate_tool_name(name: &str, span: Span) -> syn::Result<()> {
    let len = name.chars().count();
    if len == 0 {
        return Err(syn::Error::new(span, "a tool name must not be empty"));
    }
    if len > 128 {
        return Err(syn::Error::new(
            span,
            format!("tool name `{name}` is {len} characters; the spec allows at most 128"),
        ));
    }
    if let Some(c) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
    {
        return Err(syn::Error::new(
            span,
            format!(
                "tool name `{name}` contains `{c}`, which the spec does not permit: a \
                 tool name may use ASCII letters, digits, `_`, `-`, and `.` \
                 (e.g. `getUser`, `DATA_EXPORT_v2`, `admin.tools.list`)"
            ),
        ));
    }
    Ok(())
}

mod attrs;
mod codegen;
mod model;

use attrs::*;
use codegen::*;
use model::*;

// ---- small helpers -----------------------------------------------------------

/// One variable of a resource URI template.
struct TemplateVar {
    name: String,
    /// Whether every matching URI binds it. `{var}` and `{+var}` do; the
    /// other operators expand to nothing when the variable is undefined, so a
    /// URI may leave theirs out.
    required: bool,
}

/// The variables of an RFC 6570 template, for binding handler arguments.
///
/// This only finds them. The grammar is the runtime matcher's
/// (`turbomcp_server::uri_template::validate`), which the generated code
/// evaluates in a `const` so a template the matcher could never read fails to
/// compile; the obvious mistakes are reported here first, at the attribute.
fn template_vars(uri: &str) -> Result<Vec<TemplateVar>, String> {
    let mut vars = Vec::new();
    let mut rest = uri;
    while let Some(open) = rest.find(['{', '}']) {
        if rest.as_bytes()[open] == b'}' {
            return Err("unmatched `}`".into());
        }
        let close = rest[open..]
            .find('}')
            .map(|c| open + c)
            .ok_or("unclosed `{`")?;
        let body = &rest[open + 1..close];
        let (required, list) = match body.chars().next() {
            Some('+') => (true, &body[1..]),
            Some('#' | '.' | '/' | ';' | '?' | '&') => (false, &body[1..]),
            _ => (true, body),
        };
        for spec in list.split(',') {
            let name = spec
                .strip_suffix('*')
                .or_else(|| spec.split_once(':').map(|(name, _)| name))
                .unwrap_or(spec);
            vars.push(TemplateVar {
                name: name.to_owned(),
                required,
            });
        }
        rest = &rest[close + 1..];
    }
    Ok(vars)
}

/// A component's description.
enum Desc {
    /// `description = …` or the bare-string shorthand: used as written.
    Explicit(Box<Expr>),
    /// The doc comment's attributes in order (`#[doc = include_str!(…)]`
    /// included), shaped for a model at first use by `doc_description`.
    Doc(Vec<Expr>),
}

impl Desc {
    /// An expression for the description (`impl Into<String>`).
    fn tokens(&self, facade: &TokenStream) -> TokenStream {
        match self {
            Self::Explicit(e) => e.to_token_stream(),
            Self::Doc(parts) => {
                let mut joined = Vec::new();
                for (i, part) in parts.iter().enumerate() {
                    if i > 0 {
                        joined.push(quote!("\n"));
                    }
                    joined.push(part.to_token_stream());
                }
                quote!(#facade::__macros::doc_description(::core::concat!(#(#joined),*)))
            }
        }
    }
}

/// The doc comment, `#[doc = "…"]` and `#[doc = include_str!(…)]` alike.
fn doc_comment(attrs: &[Attribute]) -> Option<Desc> {
    let parts: Vec<Expr> = attrs
        .iter()
        .filter(|a| a.path().is_ident("doc"))
        .filter_map(|a| match &a.meta {
            Meta::NameValue(nv) => Some(nv.value.clone()),
            _ => None,
        })
        .collect();
    (!parts.is_empty()).then_some(Desc::Doc(parts))
}

/// `#[description("…")]` on a parameter.
fn param_description(attrs: &[Attribute]) -> syn::Result<Option<String>> {
    for a in attrs {
        if attr_named(a, "description") {
            let s = a.parse_args::<syn::LitStr>()?;
            return Ok(Some(s.value()));
        }
    }
    Ok(None)
}

/// Remove parameter helper attributes (`#[description]`, `#[mcp_header]`) so the
/// re-emitted method compiles.
fn strip_param_attrs(f: &mut ImplItemFn) {
    for input in &mut f.sig.inputs {
        if let FnArg::Typed(pt) = input {
            pt.attrs
                .retain(|a| !attr_named(a, "description") && !attr_named(a, "mcp_header"));
        }
    }
}

/// A handler's receiver must be `&self`: the server is cloned into every
/// connection and called concurrently, so mutable state belongs behind a
/// lock, and a by-value `self` would be consumed by the first call.
fn check_receiver(r: &syn::Receiver) -> syn::Result<()> {
    if !matches!(r.kind, syn::ReceiverKind::Reference(_, _, None)) {
        return Err(syn::Error::new_spanned(
            r,
            "a handler takes `&self`: the server serves requests concurrently, so keep \
             mutable state behind a lock (`Arc<Mutex<…>>`) instead",
        ));
    }
    Ok(())
}

/// Whether a handler's own generics declare a type or a const: nothing
/// could choose one when a request arrives. A lifetime is inferred at the
/// call, as it always was.
pub(super) fn chooses_types(generics: &syn::Generics) -> bool {
    generics
        .params
        .iter()
        .any(|param| !matches!(param, syn::GenericParam::Lifetime(_)))
}

/// Whether `ty` is this handler's context (`expected` is the marker and the
/// context it receives). A reference to another `…Context` (or a by-value
/// MCP context) is an error naming the right one: the generated code would
/// otherwise fail with a type mismatch pointing at the attribute.
fn check_context(ty: &Type, (marker, expected): (&str, &str)) -> syn::Result<bool> {
    // A bare name, or a path through TurboMCP: `app::RequestContext` is the
    // application's own type, an argument like any other.
    if let Type::Path(p) = ty
        && (p.path.segments.len() == 1
            || p.path
                .segments
                .first()
                .is_some_and(|first| first.ident.to_string().starts_with("turbomcp")))
        && let Some(seg) = p.path.segments.last()
    {
        let name = seg.ident.to_string();
        if matches!(
            name.as_str(),
            "CallToolContext"
                | "GetPromptContext"
                | "ReadResourceContext"
                | "CompleteContext"
                | "RequestContext"
                | "InitializeContext"
                | "CancelledContext"
                | "ListToolsContext"
                | "ListResourcesContext"
                | "ListResourceTemplatesContext"
                | "ListPromptsContext"
        ) {
            return Err(syn::Error::new_spanned(
                ty,
                format!("a {marker} takes `&{expected}` by reference, not `{name}` by value"),
            ));
        }
    }
    let Type::Reference(r) = ty else {
        return Ok(false);
    };
    let Type::Path(p) = &*r.elem else {
        return Ok(false);
    };
    let Some(seg) = p.path.segments.last() else {
        return Ok(false);
    };
    let name = seg.ident.to_string();
    if !name.ends_with("Context") {
        return Ok(false);
    }
    if name != expected {
        let hint = if name == "RequestContext" {
            " (the request's `RequestContext` is its `.base`)"
        } else {
            ""
        };
        return Err(syn::Error::new_spanned(
            ty,
            format!("a {marker} takes `&{expected}` as its context, not `&{name}`{hint}"),
        ));
    }
    if r.mutability.is_some() {
        return Err(syn::Error::new_spanned(
            ty,
            format!("take the context as `&{expected}`, not `&mut`"),
        ));
    }
    Ok(true)
}

/// `T` of a `Params<T>` parameter.
fn params_inner(ty: &Type) -> Option<&Type> {
    let Type::Path(p) = ty else { return None };
    let seg = p.path.segments.last()?;
    (seg.ident == "Params")
        .then(|| first_generic_type(seg))
        .flatten()
}

/// `T` of an `Option<T>`, or the type itself.
fn option_inner(ty: &Type) -> &Type {
    if type_is_option(ty)
        && let Type::Path(p) = ty
        && let Some(seg) = p.path.segments.last()
        && let Some(inner) = first_generic_type(seg)
    {
        return inner;
    }
    ty
}

/// Whether a type is `Option<T>` (`Option<T>`, `core::option::Option<T>`, or
/// `std::option::Option<T>` with an angle-bracketed type argument).
fn type_is_option(ty: &Type) -> bool {
    let Type::Path(p) = ty else { return false };
    if p.qself.is_some() {
        return false;
    }
    let Some(last) = p.path.segments.last() else {
        return false;
    };
    if last.ident != "Option" || first_generic_type(last).is_none() {
        return false;
    }
    match p.path.segments.len() {
        1 => true,
        3 => {
            let mut it = p.path.segments.iter();
            let first = it.next().unwrap();
            let second = it.next().unwrap();
            (first.ident == "core" || first.ident == "std") && second.ident == "option"
        }
        _ => false,
    }
}

/// The first angle-bracketed generic type argument of a path segment, if any
/// (e.g. `T` of `Json<T>`).
fn first_generic_type(seg: &syn::PathSegment) -> Option<&Type> {
    let syn::PathArguments::AngleBracketed(ab) = &seg.arguments else {
        return None;
    };
    ab.args.iter().find_map(|a| match a {
        syn::GenericArgument::Type(t) => Some(t),
        _ => None,
    })
}

/// If `ty` is `Json<T>` — possibly wrapped in `Result<_, _>` / `McpResult<_>` —
/// return `T`, the type whose schema becomes the tool's `outputSchema`. Matching
/// is by the last path segment's identifier, so `turbomcp::Json<T>` works too.
fn json_output_inner(ty: &Type) -> Option<&Type> {
    let Type::Path(p) = ty else { return None };
    let seg = p.path.segments.last()?;
    match seg.ident.to_string().as_str() {
        "Json" => first_generic_type(seg),
        "Result" | "McpResult" => json_output_inner(first_generic_type(seg)?),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn option_inner_only_unwraps_standard_option_paths() {
        for (src, expected) in [
            ("Option<u64>", "u64"),
            ("std::option::Option<String>", "String"),
            ("core::option::Option<i32>", "i32"),
            ("my_mod::Option<u64>", "my_mod :: Option < u64 >"),
        ] {
            let ty: Type = syn::parse_str(src).unwrap();
            assert_eq!(
                option_inner(&ty).to_token_stream().to_string(),
                expected,
                "{src}"
            );
        }
    }

    #[test]
    fn template_vars_tracks_required_and_optional_operators() {
        let vars = template_vars("file://{+path}{?fmt,limit}").unwrap();
        assert_eq!(vars.len(), 3);
        assert_eq!((vars[0].name.as_str(), vars[0].required), ("path", true));
        assert_eq!((vars[1].name.as_str(), vars[1].required), ("fmt", false));
        assert_eq!((vars[2].name.as_str(), vars[2].required), ("limit", false));
        assert!(template_vars("bad://{unclosed").is_err());
        assert!(template_vars("bad://unmatched}").is_err());
    }

    #[test]
    fn validate_tool_name_enforces_length_and_charset() {
        assert!(validate_tool_name("search.web_v2-beta", Span::call_site()).is_ok());
        assert!(validate_tool_name("", Span::call_site()).is_err());
        assert!(validate_tool_name(&"a".repeat(129), Span::call_site()).is_err());
        assert!(validate_tool_name("bad/name", Span::call_site()).is_err());
        assert!(validate_tool_name("bad name", Span::call_site()).is_err());
    }
}
