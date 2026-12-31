use super::*;

// ---- codegen: McpServerCore --------------------------------------------------

pub(super) fn gen_core_impl(
    target: &Target,
    args: &ServerArgs,
    registrations: &TokenStream,
    hooks: &Hooks,
) -> syn::Result<TokenStream> {
    let facade = target.facade();
    let on_initialize = hooks.initialize.as_ref().map(|(m, cfgs)| {
        quote! {
            #(#cfgs)*
            fn on_initialize(
                &self,
                ctx: &#facade::InitializeContext,
            ) -> impl ::core::future::Future<Output = #facade::McpResult<()>> + ::core::marker::Send {
                self.#m(ctx)
            }
        }
    });
    let on_cancelled = hooks.cancelled.as_ref().map(|(m, cfgs)| {
        quote! {
            #(#cfgs)*
            fn on_cancelled(
                &self,
                ctx: &#facade::CancelledContext,
                request_id: &#facade::RequestId,
                reason: ::core::option::Option<&str>,
            ) {
                self.#m(ctx, request_id, reason)
            }
        }
    });
    // Unset, the server is the crate: its `Cargo.toml` name and version,
    // so a release bump can't leave the advertised version behind.
    let name = args.name.as_ref().map_or_else(
        || quote!(::core::env!("CARGO_PKG_NAME")),
        ToTokens::to_token_stream,
    );
    let version = args.version.as_ref().map_or_else(
        || quote!(::core::env!("CARGO_PKG_VERSION")),
        ToTokens::to_token_stream,
    );
    let title_set = args.title.as_ref().map(
        |t| quote!(__info.title = ::core::option::Option::Some(::core::convert::Into::into(#t));),
    );
    let description_set = args
        .description
        .as_ref()
        .map(|d| quote!(__info = __info.with_description(#d);));
    let website_set = args
        .website_url
        .as_ref()
        .map(|u| quote!(__info = __info.with_website_url(#u);));
    let icons_set = (!args.icons.is_empty()).then(|| {
        let icons = args.icons.iter().map(|i| i.to_tokens_with(facade));
        quote!(__info = #facade::__macros::with_server_icons(__info, ::std::vec![#(#icons),*]);)
    });
    let instructions_fn = args.instructions.as_ref().map(|i| {
        quote! {
            fn instructions(&self) -> ::core::option::Option<::std::string::String> {
                ::core::option::Option::Some(::core::convert::Into::into(#i))
            }
        }
    });
    // `protocols(…)` narrows the dual-stack default. A `static` (not a
    // promoted temporary) because `ProtocolVersion` owns a `String` in its
    // `Unknown` variant, so it has a destructor and can't be const-promoted.
    let protocols_fn = if args.protocols.is_empty() {
        None
    } else {
        let variants = args
            .protocols
            .iter()
            .map(|w| protocol_variant(w, facade))
            .collect::<syn::Result<Vec<_>>>()?;
        Some(quote! {
            fn supported_versions(&self) -> &'static [#facade::ProtocolVersion] {
                static SUPPORTED: &[#facade::ProtocolVersion] = &[#(#variants),*];
                SUPPORTED
            }
        })
    };
    let core_head = target.head(Some(quote!(#facade::McpServerCore)));
    Ok(quote! {
        #core_head {
            fn server_info(&self) -> #facade::Implementation {
                #[allow(unused_mut)]
                let mut __info = #facade::Implementation::new(#name, #version);
                #title_set
                #description_set
                #website_set
                #icons_set
                __info
            }
            #instructions_fn
            #protocols_fn
            #on_initialize
            #on_cancelled
            fn register(
                &self,
                #[allow(unused_mut)]
                mut router: #facade::MethodRouter<Self>,
            ) -> #facade::MethodRouter<Self> {
                #registrations
                router
            }
        }
    })
}

// ---- codegen: tools ----------------------------------------------------------

pub(super) fn gen_tools_impl(target: &Target, tools: &[Handler]) -> TokenStream {
    let facade = target.facade();
    let head = target.head(Some(quote!(#facade::WithTools)));
    let arg_structs = tools
        .iter()
        .filter(|t| t.params.is_none())
        .map(|t| gen_args_struct(target, t));
    // One definition per tool, behind a hidden associated fn that both the
    // list and the lookup use, its schema generated once (`built_once`).
    let definitions = tools.iter().map(|t| {
        let cfgs = &t.cfgs;
        let f = tool_fn(t);
        let entry = gen_tool_list_entry(target, t);
        quote! {
            #(#cfgs)*
            #[doc(hidden)]
            #[allow(non_snake_case)]
            fn #f() -> ::std::sync::Arc<#facade::neutral::Tool> #entry
        }
    });
    let inherent = target.head(None);
    let list_pushes = tools.iter().map(|t| {
        let cfgs = &t.cfgs;
        let f = tool_fn(t);
        quote! {
            #(#cfgs)*
            __items.push(::core::clone::Clone::clone(&*Self::#f()));
        }
    });
    let call_arms = tools.iter().map(|t| gen_tool_call_arm(target, t));
    let lookup_arms = tools.iter().map(|t| {
        let cfgs = &t.cfgs;
        let name = t.wire_name();
        let f = tool_fn(t);
        quote! {
            #(#cfgs)*
            #name => ::core::option::Option::Some(Self::#f()),
        }
    });

    let list_capacity = tools.len();
    quote! {
        #(#arg_structs)*

        #inherent {
            #(#definitions)*
        }

        #head {
            #[allow(clippy::match_single_binding)]
            async fn lookup_tool(
                &self,
                _ctx: &#facade::ListToolsContext,
                name: ::std::string::String,
            ) -> #facade::McpResult<::core::option::Option<::std::sync::Arc<#facade::neutral::Tool>>> {
                ::core::result::Result::Ok(match name.as_str() {
                    #(#lookup_arms)*
                    _ => ::core::option::Option::None,
                })
            }
            async fn list_tools(
                &self,
                _ctx: &#facade::ListToolsContext,
                params: #facade::neutral::ListParams,
            ) -> #facade::McpResult<#facade::neutral::ListToolsResult> {
                params.reject_unknown_cursor("tools/list")?;
                #[allow(unused_mut)]
                let mut __items = ::std::vec::Vec::with_capacity(#list_capacity);
                #(#list_pushes)*
                ::core::result::Result::Ok(#facade::neutral::ListToolsResult::new(__items))
            }

            #[allow(unused_variables, clippy::match_single_binding)]
            async fn call_tool(
                &self,
                __tmcp_ctx: &#facade::CallToolContext,
                __tmcp_params: #facade::neutral::CallToolParams,
            ) -> #facade::McpResult<#facade::neutral::CallToolResult> {
                match __tmcp_params.name.as_str() {
                    #(#call_arms)*
                    other => ::core::result::Result::Ok(
                        #facade::neutral::CallToolResult::error(
                            ::std::format!("unknown tool: {}", other)
                        )
                    ),
                }
            }
        }
    }
}

/// The generated argument struct's name.
///
/// Qualified by the *server type*, not just the method: two `#[server]` impls
/// in one module may each have a tool of the same name, and a module-scoped
/// name would collide — surfacing as a baffling "`__Tmcp_foo_Args` is defined
/// multiple times" pointing at the attribute rather than the real cause.
pub(super) fn args_struct_ident(self_ty: &Type, t: &Handler) -> Ident {
    format_ident!("__Tmcp_{}_{}_Args", type_tag(self_ty), t.method)
}

/// An identifier-safe tag for a server type: its path segments joined
/// (`foo::Bar` → `foo_Bar`, so `a::Bar` and `b::Bar` in one module don't
/// collide), plus a token hash whenever generic arguments are present (so
/// `Wrapper<Foo>` and `Wrapper<Bar>` never collide), or a hash of the tokens
/// for anything that isn't a plain path.
pub(super) fn type_tag(self_ty: &Type) -> Ident {
    use std::hash::{Hash as _, Hasher as _};
    if let Type::Path(p) = self_ty
        && p.qself.is_none()
    {
        let joined: Vec<String> = p
            .path
            .segments
            .iter()
            .map(|s| s.ident.unraw().to_string())
            .collect();
        let has_generics = p
            .path
            .segments
            .iter()
            .any(|s| !matches!(s.arguments, syn::PathArguments::None));
        if !has_generics {
            return format_ident!("{}", joined.join("_"));
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self_ty.to_token_stream().to_string().hash(&mut hasher);
        return format_ident!("{}_{:016x}", joined.join("_"), hasher.finish());
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    self_ty.to_token_stream().to_string().hash(&mut hasher);
    format_ident!("Ty{:016x}", hasher.finish())
}

pub(super) fn gen_args_struct(target: &Target, t: &Handler) -> TokenStream {
    let facade = target.facade();
    let ident = args_struct_ident(target.ty, t);
    let cfgs = &t.cfgs;
    let serde_crate = format!("{}::__macros::serde", target.facade.path_str);
    let schemars_crate = format!("{}::__macros::schemars", target.facade.path_str);
    let fields = t.args.iter().map(|a| {
        let name = &a.ident;
        let ty = &a.ty;
        let desc = a
            .description
            .as_ref()
            .map(|d| quote!(#[schemars(description = #d)]));
        quote! { #desc pub #name: #ty, }
    });
    let (impl_generics, _, where_clause) = target.generics.split_for_impl();
    let phantom = target.is_generic().then(|| {
        let marker_elems: Vec<TokenStream> = target
            .generics
            .params
            .iter()
            .filter_map(|p| match p {
                syn::GenericParam::Type(tp) => {
                    let id = &tp.ident;
                    Some(quote!(#id))
                }
                syn::GenericParam::Lifetime(lt) => {
                    let l = &lt.lifetime;
                    Some(quote!(&#l ()))
                }
                syn::GenericParam::Const(_) => None,
            })
            .collect();
        quote! {
            #[serde(skip)]
            #[schemars(skip)]
            __tmcp_phantom: ::core::marker::PhantomData<fn() -> (#(#marker_elems,)*)>,
        }
    });
    quote! {
        #(#cfgs)*
        #[derive(
            #facade::__macros::serde::Deserialize,
            #facade::__macros::schemars::JsonSchema,
        )]
        #[serde(crate = #serde_crate)]
        #[schemars(crate = #schemars_crate)]
        #[allow(non_camel_case_types, dead_code)]
        struct #ident #impl_generics #where_clause {
            #(#fields)*
            #phantom
        }
    }
}

/// The hidden associated fn that returns a tool's definition.
fn tool_fn(t: &Handler) -> Ident {
    format_ident!(
        "__tmcp_tool_{}",
        t.method.unraw(),
        span = Span::mixed_site()
    )
}

pub(super) fn gen_tool_list_entry(target: &Target, t: &Handler) -> TokenStream {
    let self_ty = target.ty;
    let facade = target.facade();
    let ident = args_struct_ident(self_ty, t);
    let (_, ty_generics, _) = target.generics.split_for_impl();
    // The input schema: a `Params<T>`'s `T`, else the generated argument
    // struct.
    let input_ty = t
        .params
        .as_ref()
        .map_or_else(|| quote!(#ident #ty_generics), ToTokens::to_token_stream);
    let name = t.wire_name();
    let desc = t.description.as_ref().map(|d| {
        let d = d.tokens(facade);
        quote!(.with_description(#d))
    });
    let header_marks = t.args.iter().filter(|a| a.is_header).map(|a| {
        let prop = a.ident.unraw().to_string();
        // Spanned at the parameter's type, so a `#[mcp_header] lat: f64` is
        // an error on `f64` naming the rule, not a tool that every conforming
        // HTTP client has to drop from `tools/list`.
        let ty = &a.ty;
        let check = quote_spanned!(ty.span()=>
            #facade::__macros::assert_header_param::<#ty>();
        );
        quote!(#check #facade::__macros::mark_mcp_header(&mut __schema, #prop);)
    });
    // A `-> Json<T>` (optionally inside `McpResult<_>`) return produces the
    // tool's outputSchema from `T` (requires `T: schemars::JsonSchema`).
    let output_ty = t
        .output_schema
        .as_ref()
        .or_else(|| t.ret_ty.as_ref().and_then(json_output_inner));
    let output_schema = output_ty.map(|inner| {
        quote!(.with_output_schema(
            #facade::__macros::normalize_input_schema(
                #facade::__macros::serde_json::to_value(
                    #facade::__macros::schemars::schema_for!(#inner)
                ).unwrap_or_else(|_| #facade::__macros::serde_json::Value::Object(
                    ::core::default::Default::default()
                ))
            )
        ))
    });
    // Explicit `#[tool(task = ...)]` support: `Optional`, `Required`, or
    // `Forbidden`. Unspecified tools leave `task_support` unset so the server's
    // `with_undeclared_task_support` policy decides without side-channel coupling.
    let task_support = t.task_support.map(|kind| match kind {
        TaskSupportKind::Optional => {
            quote!(.with_task_support(#facade::neutral::TaskSupport::Optional))
        }
        TaskSupportKind::Required => {
            quote!(.with_task_support(#facade::neutral::TaskSupport::Required))
        }
        TaskSupportKind::Forbidden => {
            quote!(.with_task_support(#facade::neutral::TaskSupport::Forbidden))
        }
    });
    let defer_task = t.defer_task.then(|| quote!(.with_deferred_task()));
    let title = t.title.as_ref().map(|s| quote!(.with_title(#s)));
    // Behavior hints (`read_only`, `destructive`, …) → `ToolAnnotations`.
    let annotations = t.hints.any().then(|| {
        let set = [
            ("read_only_hint", t.hints.read_only),
            ("destructive_hint", t.hints.destructive),
            ("idempotent_hint", t.hints.idempotent),
            ("open_world_hint", t.hints.open_world),
        ]
        .into_iter()
        .filter_map(|(field, v)| {
            let field = Ident::new(field, proc_macro2::Span::call_site());
            v.map(|v| quote!(__annotations.#field = ::core::option::Option::Some(#v);))
        })
        .collect::<Vec<_>>();
        quote!(.with_annotations({
            let mut __annotations = #facade::neutral::ToolAnnotations::new();
            #(#set)*
            __annotations
        }))
    });
    let tags = t.tags_meta(facade);
    let scopes = t.scopes_meta(facade);
    let extras = t.icons_and_meta(facade);
    let ui = t.ui.as_ref().map(|ui| ui.to_tokens_with(facade));
    // `schema_extend` merges before the schema is closed, so an explicit
    // `additionalProperties` or `unevaluatedProperties` wins, and a branch
    // the extension adds is closed the way a derived one is.
    let schema_extend = t
        .schema_extend
        .as_ref()
        .map(|s| quote!(__schema = #facade::__macros::extend_object_schema(__schema, #s);));
    let build = quote! {
        let mut __schema = #facade::__macros::normalize_input_schema(
            #facade::__macros::serde_json::to_value(
                #facade::__macros::schemars::schema_for!(#input_ty)
            ).unwrap_or_else(|_| #facade::__macros::serde_json::Value::Object(
                ::core::default::Default::default()
            ))
        );
        #schema_extend
        __schema = #facade::__macros::close_object_schema(__schema);
        #(#header_marks)*
        ::std::sync::Arc::new(#facade::neutral::Tool::new(#name, __schema)
            #desc #title #annotations #output_schema #task_support #defer_task #tags #scopes #extras #ui)
    };
    built_once(target, &quote!(#facade::neutral::Tool), &tool_fn(t), &build)
}

pub(super) fn gen_tool_call_arm(target: &Target, t: &Handler) -> TokenStream {
    let self_ty = target.ty;
    let facade = target.facade();
    let cfgs = &t.cfgs;
    let ident = args_struct_ident(self_ty, t);
    let name = t.wire_name();
    let method = &t.method;
    let call_args = t.call_args(facade, |a| {
        let f = &a.ident;
        quote!(__args.#f)
    });
    // `#[tool(scopes(…))]`: deny the call unless the caller holds every scope.
    // The error names all of them (one step-up asks for everything the tool
    // needs); the router makes it a tool error and a step-up challenge.
    let scope_guard = (!t.scopes.is_empty()).then(|| {
        let scopes = &t.scopes;
        quote! {
            if !__tmcp_ctx.base.has_scopes(&[#(#scopes),*]) {
                return ::core::result::Result::Err(
                    #facade::McpError::insufficient_scope([#(#scopes),*])
                );
            }
        }
    });
    let decode = (t.params.is_some() || !t.args.is_empty()).then(|| {
        let (_, ty_generics, _) = target.generics.split_for_impl();
        let binding = if let Some(ty) = &t.params {
            quote!(__tmcp_whole: #ty)
        } else {
            quote!(__args: #ident #ty_generics)
        };
        quote! {
            let #binding = match #facade::__macros::decode_arguments(__tmcp_params.arguments) {
                ::core::result::Result::Ok(a) => a,
                ::core::result::Result::Err(e) => {
                    return ::core::result::Result::Ok(
                        #facade::neutral::CallToolResult::error(
                            ::std::format!("invalid arguments for tool '{}': {}", #name, e)
                        )
                    );
                }
            };
        }
    });
    // Spanned at the return type, so a value no conversion accepts is
    // reported there rather than at `#[server]`.
    let ret = t.ret_span();
    let at_ret = respanned(facade, ret);
    let invoke = quote_spanned! {ret=>
        #at_ret::IntoCallToolResult::into_call_tool_result_for(
            self.#method(#(#call_args),*).await,
            __tmcp_ctx,
        )
    };
    let convert = if t.boxed {
        quote! {
            let __tmcp_fut: ::core::pin::Pin<
                ::std::boxed::Box<
                    dyn ::core::future::Future<
                        Output = #facade::McpResult<#facade::neutral::CallToolResult>,
                    > + ::core::marker::Send + '_,
                >,
            > = ::std::boxed::Box::pin(async move {
                #invoke
            });
            __tmcp_fut.await
        }
    } else {
        invoke
    };
    quote! {
        #(#cfgs)*
        #name => {
            #scope_guard
            #decode
            #convert
        }
    }
}

/// `tokens` with every span set to `span`. The facade path is built at
/// the call site; a conversion respans it so that rustc reports the whole
/// call, not only its arguments, at the handler's return type.
fn respanned(tokens: &TokenStream, span: Span) -> TokenStream {
    tokens
        .clone()
        .into_iter()
        .map(|mut t| {
            t.set_span(span);
            t
        })
        .collect()
}

/// The body of a hidden builder fn `f` that returns `Arc<#ty>` from
/// `build`, an expression (or statements ending in one): built once and
/// shared after, so that a lookup hands out the same `Arc` each time and the
/// dispatcher's validator cache, keyed by pointer, holds. A concrete
/// server keeps it in a `static`; a generic one can't (a `static` in a
/// generic impl is one for every instantiation, and E0401 forbids naming the
/// type parameters in it), so it keeps one per server type.
fn built_once(target: &Target, ty: &TokenStream, f: &Ident, build: &TokenStream) -> TokenStream {
    let facade = target.facade();
    if target.is_generic() {
        quote!({
            #facade::__macros::built_once::<Self, #ty>(
                ::core::stringify!(#f),
                || { #build },
            )
        })
    } else {
        quote!({
            static __BUILT: ::std::sync::LazyLock<::std::sync::Arc<#ty>> =
                ::std::sync::LazyLock::new(|| { #build });
            ::std::sync::Arc::clone(&*__BUILT)
        })
    }
}

// ---- codegen: resources ------------------------------------------------------

pub(super) fn gen_resources_impl(target: &Target, resources: &[Handler]) -> TokenStream {
    let facade = target.facade();
    let head = target.head(Some(quote!(#facade::WithResources)));
    let inherent = target.head(None);
    let is_template = |r: &Handler| {
        let HandlerKind::Resource { uri, .. } = &r.kind else {
            unreachable!()
        };
        uri.contains('{')
    };
    let fixed: Vec<&Handler> = resources.iter().filter(|r| !is_template(r)).collect();
    let templated: Vec<&Handler> = resources.iter().filter(|r| is_template(r)).collect();

    let res_fn = |r: &Handler| {
        format_ident!(
            "__tmcp_resource_{}",
            r.method.unraw(),
            span = Span::mixed_site()
        )
    };
    let tmpl_fn = |r: &Handler| {
        format_ident!(
            "__tmcp_template_{}",
            r.method.unraw(),
            span = Span::mixed_site()
        )
    };

    let fixed_defs = fixed.iter().map(|r| {
        let cfgs = &r.cfgs;
        let f = res_fn(r);
        let uri = r.resource_uri();
        let name = r.wire_name();
        let meta = resource_metadata(r, facade);
        let build =
            quote!(::std::sync::Arc::new(#facade::neutral::Resource::new(#uri, #name) #meta));
        let body = built_once(target, &quote!(#facade::neutral::Resource), &f, &build);
        quote! {
            #(#cfgs)*
            #[doc(hidden)]
            #[allow(non_snake_case)]
            fn #f() -> ::std::sync::Arc<#facade::neutral::Resource> #body
        }
    });

    let template_defs = templated.iter().map(|r| {
        let cfgs = &r.cfgs;
        let f = tmpl_fn(r);
        let uri = r.resource_uri();
        let name = r.wire_name();
        let meta = resource_metadata(r, facade);
        let build =
            quote!(::std::sync::Arc::new(#facade::neutral::ResourceTemplate::new(#uri, #name) #meta));
        let body = built_once(target, &quote!(#facade::neutral::ResourceTemplate), &f, &build);
        quote! {
            #(#cfgs)*
            #[doc(hidden)]
            #[allow(non_snake_case)]
            fn #f() -> ::std::sync::Arc<#facade::neutral::ResourceTemplate> #body
        }
    });

    // resources/list — concrete resources only (templates go to templates/list).
    let list_pushes = fixed.iter().map(|r| {
        let cfgs = &r.cfgs;
        let f = res_fn(r);
        quote! {
            #(#cfgs)*
            __items.push(::core::clone::Clone::clone(&*Self::#f()));
        }
    });

    // resources/templates/list — parameterized URIs.
    let template_pushes = templated.iter().map(|r| {
        let cfgs = &r.cfgs;
        let f = tmpl_fn(r);
        quote! {
            #(#cfgs)*
            __items.push(::core::clone::Clone::clone(&*Self::#f()));
        }
    });

    let lookup_resource_arms = fixed.iter().map(|r| {
        let cfgs = &r.cfgs;
        let uri = r.resource_uri();
        let f = res_fn(r);
        quote! {
            #(#cfgs)*
            #uri => ::core::option::Option::Some(::core::clone::Clone::clone(&*Self::#f())),
        }
    });

    // One resolver picks the template that serves a URI: the first whose
    // pattern matches and whose typed captures all parse. Both
    // `lookup_resource_template` (what visibility and scopes judge) and
    // `read_resource` (what runs) go through it, so the template judged is
    // the template served.
    let resolve_checks = templated.iter().enumerate().map(|(i, r)| {
        let cfgs = &r.cfgs;
        let uri = r.resource_uri();
        let index = i as u32;
        let parses = r.args.iter().map(|a| {
            let ty = &a.ty;
            let arg_name = a.ident.unraw().to_string();
            let inner = option_inner(ty);
            quote_spanned! {inner.span()=>
                if !__vars.iter().find(|(k, _)| k == #arg_name).is_none_or(|(_, __v)| {
                    #facade::__macros::parse_argument::<#inner>(#arg_name, __v).is_ok()
                }) {
                    break '__tmcp_try_tmpl;
                }
            }
        });
        quote! {
            #(#cfgs)*
            '__tmcp_try_tmpl: {
                if let ::core::option::Option::Some(__vars) =
                    #facade::__macros::match_uri_template(#uri, uri)
                {
                    #(#parses)*
                    return ::core::option::Option::Some((#index, __vars));
                }
            }
        }
    });

    let lookup_template_arms = templated.iter().enumerate().map(|(i, r)| {
        let cfgs = &r.cfgs;
        let f = tmpl_fn(r);
        let index = i as u32;
        quote! {
            #(#cfgs)*
            ::core::option::Option::Some((#index, _)) => {
                ::core::option::Option::Some(::core::clone::Clone::clone(&*Self::#f()))
            }
        }
    });

    let fixed_arms = fixed.iter().map(|r| {
        let cfgs = &r.cfgs;
        let uri = r.resource_uri();
        let method = &r.method;
        let scope_guard = (!r.scopes.is_empty()).then(|| {
            let scopes = &r.scopes;
            quote! {
                if !__tmcp_ctx.base.has_scopes(&[#(#scopes),*]) {
                    return ::core::result::Result::Err(
                        #facade::McpError::insufficient_scope([#(#scopes),*])
                    );
                }
            }
        });
        let call_args = r.call_args(facade, |_| {
            quote!(::core::compile_error!("fixed resource takes no args"))
        });
        let ret = r.ret_span();
        let at_ret = respanned(facade, ret);
        let convert = quote_spanned! {ret=>
            #at_ret::IntoReadResourceResult::into_read_resource_result(
                self.#method(#(#call_args),*).await,
                #uri,
            )
        };
        let default_mime = declared_mime_default(r);
        quote! {
            #(#cfgs)*
            #uri => {
                #scope_guard
                return #convert #default_mime;
            }
        }
    });

    let fixed_capacity = fixed.len();
    let templated_capacity = templated.len();
    // Each templated resource, matched and parsed in one pass so typed
    // captures (and `String` clones) are only parsed once on `resources/read`.
    let template_dispatch_arms = templated.iter().map(|r| {
        let cfgs = &r.cfgs;
        let uri = r.resource_uri();
        let method = &r.method;
        let default_mime = declared_mime_default(r);
        let scope_guard = (!r.scopes.is_empty()).then(|| {
            let scopes = &r.scopes;
            quote! {
                if !__tmcp_ctx.base.has_scopes(&[#(#scopes),*]) {
                    return ::core::result::Result::Err(
                        #facade::McpError::insufficient_scope([#(#scopes),*])
                    );
                }
            }
        });
        let extracts = r.args.iter().map(|a| {
            let ident = &a.ident;
            let ty = &a.ty;
            let arg_name = a.ident.unraw().to_string();
            let inner = option_inner(ty);
            let parse = quote_spanned! {inner.span()=>
                match #facade::__macros::parse_argument::<#inner>(#arg_name, __v) {
                    ::core::result::Result::Ok(__parsed) => __parsed,
                    ::core::result::Result::Err(_) => break '__tmcp_try_tmpl,
                }
            };
            if a.is_option {
                quote! {
                    let #ident: #ty = match __vars.iter().find(|(k, _)| k == #arg_name).map(|(_, v)| v) {
                        ::core::option::Option::Some(__v) => ::core::option::Option::Some(#parse),
                        ::core::option::Option::None => ::core::option::Option::None,
                    };
                }
            } else {
                quote! {
                    let #ident: #ty = match __vars.iter().find(|(k, _)| k == #arg_name).map(|(_, v)| v) {
                        ::core::option::Option::Some(__v) => #parse,
                        ::core::option::Option::None => break '__tmcp_try_tmpl,
                    };
                }
            }
        });
        let call_args = r.call_args(facade, |a| {
            let f = &a.ident;
            quote!(#f)
        });
        let ret = r.ret_span();
        let at_ret = respanned(facade, ret);
        let convert = quote_spanned! {ret=>
            #at_ret::IntoReadResourceResult::into_read_resource_result(
                self.#method(#(#call_args),*).await,
                __uri,
            )
        };
        quote! {
            #(#cfgs)*
            '__tmcp_try_tmpl: {
                if let ::core::option::Option::Some(__vars) =
                    #facade::__macros::match_uri_template(#uri, __uri)
                {
                    #(#extracts)*
                    #scope_guard
                    return #convert #default_mime;
                }
            }
        }
    });

    let templates_list_fn = (!templated.is_empty()).then(|| {
        quote! {
            async fn list_resource_templates(
                &self,
                _ctx: &#facade::ListResourceTemplatesContext,
                params: #facade::neutral::ListParams,
            ) -> #facade::McpResult<#facade::neutral::ListResourceTemplatesResult> {
                params.reject_unknown_cursor("resources/templates/list")?;
                #[allow(unused_mut)]
                let mut __items = ::std::vec::Vec::with_capacity(#templated_capacity);
                #(#template_pushes)*
                ::core::result::Result::Ok(
                    #facade::neutral::ListResourceTemplatesResult::new(__items)
                )
            }
        }
    });

    // Every URI checked against the matcher's own grammar at compile time,
    // blamed on its attribute.
    let grammar_checks = resources.iter().map(|r| {
        let cfgs = &r.cfgs;
        let uri = r.resource_uri();
        let HandlerKind::Resource { span, .. } = &r.kind else {
            unreachable!("resources only")
        };
        quote_spanned! {*span=>
            #(#cfgs)*
            const _: () = if let ::core::result::Result::Err(__why) =
                #facade::__macros::validate_uri_template(#uri)
            {
                ::core::panic!("{}", __why.as_str());
            };
        }
    });
    quote! {
        #(#grammar_checks)*

        #inherent {
            #(#fixed_defs)*
            #(#template_defs)*

            /// The template serving `uri`, with its captures.
            #[doc(hidden)]
            #[allow(unused_variables, clippy::type_complexity)]
            fn __tmcp_resolve_template(
                uri: &str,
            ) -> ::core::option::Option<(u32, ::std::vec::Vec<(::std::string::String, ::std::string::String)>)> {
                #(#resolve_checks)*
                ::core::option::Option::None
            }
        }

        #head {
            #[allow(clippy::match_single_binding)]
            async fn lookup_resource(
                &self,
                _ctx: &#facade::ListResourcesContext,
                uri: ::std::string::String,
            ) -> #facade::McpResult<::core::option::Option<#facade::neutral::Resource>> {
                ::core::result::Result::Ok(match uri.as_str() {
                    #(#lookup_resource_arms)*
                    _ => ::core::option::Option::None,
                })
            }

            #[allow(unused_variables, clippy::match_single_binding)]
            async fn lookup_resource_template(
                &self,
                _ctx: &#facade::ListResourceTemplatesContext,
                uri: ::std::string::String,
            ) -> #facade::McpResult<::core::option::Option<#facade::neutral::ResourceTemplate>> {
                ::core::result::Result::Ok(match Self::__tmcp_resolve_template(uri.as_str()) {
                    #(#lookup_template_arms)*
                    _ => ::core::option::Option::None,
                })
            }

            async fn list_resources(
                &self,
                _ctx: &#facade::ListResourcesContext,
                params: #facade::neutral::ListParams,
            ) -> #facade::McpResult<#facade::neutral::ListResourcesResult> {
                params.reject_unknown_cursor("resources/list")?;
                #[allow(unused_mut)]
                let mut __items = ::std::vec::Vec::with_capacity(#fixed_capacity);
                #(#list_pushes)*
                ::core::result::Result::Ok(#facade::neutral::ListResourcesResult::new(__items))
            }

            #templates_list_fn

            #[allow(unused_variables, clippy::match_single_binding)]
            async fn read_resource(
                &self,
                __tmcp_ctx: &#facade::ReadResourceContext,
                __tmcp_params: #facade::neutral::ReadResourceParams,
            ) -> #facade::McpResult<#facade::neutral::ReadResourceResult> {
                let __uri = __tmcp_params.uri.as_str();
                match __uri {
                    #(#fixed_arms)*
                    _ => {}
                }
                #(#template_dispatch_arms)*
                ::core::result::Result::Err(
                    #facade::McpError::resource_not_found(__uri)
                )
            }
        }
    }
}

/// The tail that carries a declared `mime_type` into the *read* result.
///
/// `resources/list` advertised it and `resources/read` did not, so a client
/// that consulted the catalogue and then read the resource got two different
/// answers. Applied as a default: a handler returning its own `ResourceContents`
/// with a MIME type keeps it.
pub(super) fn declared_mime_default(r: &Handler) -> TokenStream {
    match r.mime_type.as_ref() {
        Some(m) => quote!(.map(|__r| __r.with_default_mime_type(#m))),
        None => quote!(),
    }
}

/// The builder tail carrying a resource's optional metadata. `Resource` and
/// `ResourceTemplate` expose the same setters, so one generator serves both.
pub(super) fn resource_metadata(r: &Handler, facade: &TokenStream) -> TokenStream {
    let desc = r.description.as_ref().map(|d| {
        let d = d.tokens(facade);
        quote!(.with_description(#d))
    });
    let title = r.title.as_ref().map(|t| quote!(.with_title(#t)));
    let mime = r.mime_type.as_ref().map(|m| quote!(.with_mime_type(#m)));
    let tags = r.tags_meta(facade);
    let scopes = r.scopes_meta(facade);
    let extras = r.icons_and_meta(facade);
    let size = r.size.as_ref().map(|n| quote!(.with_size(#n)));
    let annotations = (!r.audience.is_empty() || r.priority.is_some()).then(|| {
        let audience = r.audience.iter().map(|role| role.to_tokens_with(facade));
        let priority = r
            .priority
            .as_ref()
            .map(|p| quote!(__annotations.priority = ::core::option::Option::Some(#p);));
        quote!(.with_annotations({
            let mut __annotations = #facade::neutral::Annotations::new();
            __annotations.audience = ::std::vec![#(#audience),*];
            #priority
            __annotations
        }))
    });
    quote!(#desc #title #mime #size #annotations #tags #scopes #extras)
}

// ---- codegen: prompts --------------------------------------------------------

pub(super) fn gen_prompts_impl(target: &Target, prompts: &[Handler]) -> TokenStream {
    let facade = target.facade();
    let head = target.head(Some(quote!(#facade::WithPrompts)));
    let inherent = target.head(None);
    let prompt_fn = |p: &Handler| {
        format_ident!(
            "__tmcp_prompt_{}",
            p.method.unraw(),
            span = Span::mixed_site()
        )
    };

    let definitions = prompts.iter().map(|p| {
        let cfgs = &p.cfgs;
        let f = prompt_fn(p);
        let entry = gen_prompt_list_entry(p, facade);
        let body = built_once(
            target,
            &quote!(#facade::neutral::Prompt),
            &f,
            &quote!(::std::sync::Arc::new(#entry)),
        );
        quote! {
            #(#cfgs)*
            #[doc(hidden)]
            #[allow(non_snake_case)]
            fn #f() -> ::std::sync::Arc<#facade::neutral::Prompt> #body
        }
    });
    let list_pushes = prompts.iter().map(|p| {
        let cfgs = &p.cfgs;
        let f = prompt_fn(p);
        quote! {
            #(#cfgs)*
            __items.push(::core::clone::Clone::clone(&*Self::#f()));
        }
    });
    let lookup_arms = prompts.iter().map(|p| {
        let cfgs = &p.cfgs;
        let name = p.wire_name();
        let f = prompt_fn(p);
        quote! {
            #(#cfgs)*
            #name => ::core::option::Option::Some(::core::clone::Clone::clone(&*Self::#f())),
        }
    });
    let get_arms = prompts.iter().map(|p| gen_prompt_get_arm(p, facade));
    let list_capacity = prompts.len();
    quote! {
        #inherent {
            #(#definitions)*
        }

        #head {
            #[allow(clippy::match_single_binding)]
            async fn lookup_prompt(
                &self,
                _ctx: &#facade::ListPromptsContext,
                name: ::std::string::String,
            ) -> #facade::McpResult<::core::option::Option<#facade::neutral::Prompt>> {
                ::core::result::Result::Ok(match name.as_str() {
                    #(#lookup_arms)*
                    _ => ::core::option::Option::None,
                })
            }

            async fn list_prompts(
                &self,
                _ctx: &#facade::ListPromptsContext,
                params: #facade::neutral::ListParams,
            ) -> #facade::McpResult<#facade::neutral::ListPromptsResult> {
                params.reject_unknown_cursor("prompts/list")?;
                #[allow(unused_mut)]
                let mut __items = ::std::vec::Vec::with_capacity(#list_capacity);
                #(#list_pushes)*
                ::core::result::Result::Ok(#facade::neutral::ListPromptsResult::new(__items))
            }

            #[allow(unused_variables, clippy::match_single_binding)]
            async fn get_prompt(
                &self,
                __tmcp_ctx: &#facade::GetPromptContext,
                __tmcp_params: #facade::neutral::GetPromptParams,
            ) -> #facade::McpResult<#facade::neutral::GetPromptResult> {
                match __tmcp_params.name.as_str() {
                    #(#get_arms)*
                    other => ::core::result::Result::Err(
                        #facade::McpError::invalid_params(
                            ::std::format!("unknown prompt: {}", other)
                        )
                    ),
                }
            }
        }
    }
}

pub(super) fn gen_prompt_list_entry(p: &Handler, facade: &TokenStream) -> TokenStream {
    let name = p.wire_name();
    let desc = p.description.as_ref().map(|d| {
        let d = d.tokens(facade);
        quote!(.with_description(#d))
    });
    let title = p.title.as_ref().map(|t| quote!(.with_title(#t)));
    let args = p.args.iter().map(|a| {
        let arg_name = a.ident.unraw().to_string();
        let req = (!a.is_option).then(|| quote!(.with_required(true)));
        let adesc = a
            .description
            .as_ref()
            .map(|d| quote!(.with_description(#d)));
        quote!(.with_argument(#facade::neutral::PromptArgument::new(#arg_name) #req #adesc))
    });
    let tags = p.tags_meta(facade);
    let extras = p.icons_and_meta(facade);
    let scopes = p.scopes_meta(facade);
    let prompt =
        quote!(#facade::neutral::Prompt::new(#name) #desc #title #tags #scopes #extras #(#args)*);
    // A `Params<T>` prompt's arguments are `T`'s properties.
    match &p.params {
        Some(ty) => quote! {{
            let mut __prompt = #prompt;
            __prompt.arguments = #facade::__macros::prompt_arguments(
                &#facade::__macros::serde_json::to_value(
                    #facade::__macros::schemars::schema_for!(#ty)
                ).unwrap_or_default()
            );
            __prompt
        }},
        None => prompt,
    }
}

/// `let #ident: #ty = …` from a string-valued `source`
/// (`Option<&String>`): parsed with `FromStr` (spanned at the type, so a
/// type that can't be parsed is an error there), `None` for an absent
/// `Option<…>` and `missing` otherwise.
///
/// `refuse` replaces a parse failure's error (a template capture that
/// doesn't parse names no resource, so it is not found, not invalid).
pub(super) fn parsed_binding(
    facade: &TokenStream,
    a: &ArgParam,
    source: &TokenStream,
    missing: &TokenStream,
    refuse: Option<&TokenStream>,
) -> TokenStream {
    let ident = &a.ident;
    let ty = &a.ty;
    let arg_name = a.ident.unraw().to_string();
    let inner = option_inner(ty);
    let map_err = refuse.map(|e| quote!(.map_err(|_| #e)));
    let parse = quote_spanned! {inner.span()=>
        #facade::__macros::parse_argument::<#inner>(#arg_name, __v) #map_err ?
    };
    if a.is_option {
        quote! {
            let #ident: #ty = match #source {
                ::core::option::Option::Some(__v) => ::core::option::Option::Some(#parse),
                ::core::option::Option::None => ::core::option::Option::None,
            };
        }
    } else {
        quote! {
            let #ident: #ty = match #source {
                ::core::option::Option::Some(__v) => #parse,
                ::core::option::Option::None => #missing,
            };
        }
    }
}

pub(super) fn gen_prompt_get_arm(p: &Handler, facade: &TokenStream) -> TokenStream {
    let cfgs = &p.cfgs;
    let name = p.wire_name();
    let method = &p.method;
    let extracts = p.args.iter().map(|a| {
        let arg_name = a.ident.unraw().to_string();
        parsed_binding(
            facade,
            a,
            &quote!(__tmcp_params.arguments.get(#arg_name)),
            &quote!(
                return ::core::result::Result::Err(#facade::McpError::invalid_params(
                    ::std::format!("missing required prompt argument '{}'", #arg_name)
                ))
            ),
            None,
        )
    });
    // A `Params<T>` prompt: its string arguments, each read as its field's
    // type.
    let whole = p.params.as_ref().map(|ty| {
        quote! {
            let __tmcp_whole: #ty = match #facade::__macros::decode_prompt_arguments(
                __tmcp_params.arguments
            ) {
                ::core::result::Result::Ok(w) => w,
                ::core::result::Result::Err(e) => return ::core::result::Result::Err(
                    #facade::McpError::invalid_params(
                        ::std::format!("arguments for prompt '{}': {}", #name, e)
                    )
                ),
            };
        }
    });
    let scope_guard = (!p.scopes.is_empty()).then(|| {
        let scopes = &p.scopes;
        quote! {
            if !__tmcp_ctx.base.has_scopes(&[#(#scopes),*]) {
                return ::core::result::Result::Err(
                    #facade::McpError::insufficient_scope([#(#scopes),*])
                );
            }
        }
    });
    let call_args = p.call_args(facade, |a| {
        let f = &a.ident;
        quote!(#f)
    });
    let ret = p.ret_span();
    let at_ret = respanned(facade, ret);
    let convert = quote_spanned! {ret=>
        #at_ret::IntoGetPromptResult::into_get_prompt_result(
            self.#method(#(#call_args),*).await
        )
    };
    quote! {
        #(#cfgs)*
        #name => {
            #scope_guard
            #(#extracts)*
            #whole
            #convert
        }
    }
}

// ---- codegen: completions ----------------------------------------------------

pub(super) enum CompletionSlot {
    Ctx,
    Params,
}

/// The single `#[completion]` handler: its method name and parameter ordering
/// (supporting either `(&self, &CompleteContext, CompleteParams)` or
/// `(&self, CompleteParams, &CompleteContext)`).
pub(super) struct CompletionHandler {
    pub(super) method: Ident,
    pub(super) slots: Vec<CompletionSlot>,
    pub(super) cfgs: Vec<Attribute>,
}

impl CompletionHandler {
    pub(super) fn parse(f: &ImplItemFn) -> syn::Result<Self> {
        if f.sig.asyncness.is_none() {
            return Err(syn::Error::new(
                f.sig.span(),
                "handler methods must be `async`",
            ));
        }
        if super::chooses_types(&f.sig.generics) {
            return Err(syn::Error::new_spanned(
                &f.sig.generics,
                "handler methods may not declare their own generic parameters",
            ));
        }
        let mut has_receiver = false;
        let mut slots = Vec::new();
        let mut ctx_count = 0usize;
        let mut value_params = 0usize;
        for input in &f.sig.inputs {
            let pt = match input {
                FnArg::Receiver(r) => {
                    check_receiver(r)?;
                    has_receiver = true;
                    continue;
                }
                FnArg::Typed(pt) => pt,
            };
            if check_context(&pt.ty, ("#[completion]", "CompleteContext"))? {
                ctx_count += 1;
                if ctx_count > 1 {
                    return Err(syn::Error::new(
                        pt.ty.span(),
                        "a handler takes its context once",
                    ));
                }
                slots.push(CompletionSlot::Ctx);
            } else {
                value_params += 1;
                slots.push(CompletionSlot::Params);
            }
        }
        if !has_receiver {
            return Err(syn::Error::new(
                f.sig.span(),
                "handler methods must take `&self`",
            ));
        }
        if value_params != 1 {
            return Err(syn::Error::new(
                f.sig.span(),
                "a #[completion] handler takes exactly one `neutral::CompleteParams` \
                 argument (plus an optional `&CompleteContext`)",
            ));
        }
        let cfgs = f
            .attrs
            .iter()
            .filter(|a| a.path().is_ident("cfg"))
            .cloned()
            .collect();
        Ok(Self {
            method: f.sig.ident.clone(),
            slots,
            cfgs,
        })
    }
}

pub(super) fn gen_completions_impl(target: &Target, c: &CompletionHandler) -> TokenStream {
    let facade = target.facade();
    let head = target.head(Some(quote!(#facade::WithCompletions)));
    let method = &c.method;
    let cfgs = &c.cfgs;
    let args = c.slots.iter().map(|s| match s {
        CompletionSlot::Ctx => quote!(__tmcp_ctx),
        CompletionSlot::Params => quote!(__tmcp_params),
    });
    quote! {
        #(#cfgs)*
        #head {
            #[allow(unused_variables)]
            async fn complete(
                &self,
                __tmcp_ctx: &#facade::CompleteContext,
                __tmcp_params: #facade::neutral::CompleteParams,
            ) -> #facade::McpResult<#facade::neutral::CompleteResult> {
                self.#method(#(#args),*).await
            }
        }
    }
}
