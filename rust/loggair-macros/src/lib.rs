//! Procedural macros `#[track]` (entry/exit) and `#[spy]` (entry/exit + parameter values)
//! for the `loggair` crate.
//!
//! Features:
//! - Decorates free functions (`fn` and `async fn`) and `impl` blocks (wrapping methods
//!   in place while skipping `_`-prefixed private helpers, `const fn`, and `#[track(skip)]` /
//!   `#[spy(skip)]` methods).
//! - Gates every call on a per-callsite `(AtomicU64 generation, AtomicU8 threshold)` pair
//!   before building strings, so disabled `TRAIL` tracing costs two `Relaxed`/`Acquire`
//!   atomic loads (~0.5 ns).
//! - Stamps the record's `{name}`, `{function}`, `{file}`, and `{line}` at the decorated
//!   function's definition site, while capturing the caller's `file:line` via `#[track_caller]`.
//! - Renders `Confluid` (`SpyRender`) arguments as YAML documents, `Debug` arguments via
//!   `{:?}`, and non-`Debug` arguments as `<TypeName>` via 3-tier autoref specialization.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote, quote_spanned};
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{
    parse_macro_input, Attribute, Expr, ExprLit, FnArg, Ident, ImplItem, ImplItemFn, Item, ItemFn,
    ItemImpl, Lit, Meta, Pat, PatIdent, PatType, Signature, Token, Type,
};

#[derive(Clone, Default)]
struct TraceAttr {
    level: Option<String>,
    timing: Option<bool>,
    cap: Option<Expr>,
    multiline: Option<bool>,
    skip: bool,
}

impl Parse for TraceAttr {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut out = TraceAttr::default();
        if input.is_empty() {
            return Ok(out);
        }
        let metas = Punctuated::<Meta, Token![,]>::parse_terminated(input)?;
        for meta in metas {
            match meta {
                Meta::Path(path) if path.is_ident("skip") => {
                    out.skip = true;
                }
                Meta::NameValue(nv) if nv.path.is_ident("level") => {
                    if let Expr::Lit(ExprLit {
                        lit: Lit::Str(s), ..
                    }) = nv.value
                    {
                        out.level = Some(s.value());
                    } else {
                        return Err(syn::Error::new_spanned(
                            nv.value,
                            "loggair: `level` expects a string literal, e.g. level = \"DEBUG\"",
                        ));
                    }
                }
                Meta::NameValue(nv) if nv.path.is_ident("timing") => {
                    if let Expr::Lit(ExprLit {
                        lit: Lit::Bool(b), ..
                    }) = nv.value
                    {
                        out.timing = Some(b.value());
                    } else {
                        return Err(syn::Error::new_spanned(
                            nv.value,
                            "loggair: `timing` expects a boolean literal (`true` or `false`)",
                        ));
                    }
                }
                Meta::NameValue(nv) if nv.path.is_ident("multiline") => {
                    if let Expr::Lit(ExprLit {
                        lit: Lit::Bool(b), ..
                    }) = nv.value
                    {
                        out.multiline = Some(b.value());
                    } else {
                        return Err(syn::Error::new_spanned(
                            nv.value,
                            "loggair: `multiline` expects a boolean literal (`true` or `false`)",
                        ));
                    }
                }
                Meta::NameValue(nv) if nv.path.is_ident("cap") => {
                    out.cap = Some(nv.value);
                }
                other => {
                    return Err(syn::Error::new_spanned(
                        other,
                        "loggair: unknown attribute option; valid options are `level`, `timing`, `cap`, `multiline`, `skip`",
                    ));
                }
            }
        }
        Ok(out)
    }
}

fn resolve_level_tokens(attr: &TraceAttr, span: proc_macro2::Span) -> syn::Result<TokenStream2> {
    let raw = attr.level.as_deref().unwrap_or("TRAIL");
    match raw.trim().to_ascii_uppercase().as_str() {
        "TRACE" => Ok(quote! { ::loggair::Level::Trace }),
        "TRAIL" => Ok(quote! { ::loggair::Level::Trail }),
        "DEBUG" => Ok(quote! { ::loggair::Level::Debug }),
        "INFO" => Ok(quote! { ::loggair::Level::Info }),
        "SUCCESS" => Ok(quote! { ::loggair::Level::Success }),
        "WARNING" => Ok(quote! { ::loggair::Level::Warning }),
        "ERROR" => Ok(quote! { ::loggair::Level::Error }),
        "CRITICAL" => Ok(quote! { ::loggair::Level::Critical }),
        _ => Err(syn::Error::new(
            span,
            format!(
                "loggair: invalid level {raw:?}; expected one of TRACE, TRAIL, DEBUG, INFO, SUCCESS, WARNING, ERROR, CRITICAL"
            ),
        )),
    }
}

fn type_display_name(ty: &Type) -> String {
    match ty {
        Type::Path(tp) => tp
            .path
            .segments
            .last()
            .map(|s| s.ident.to_string())
            .unwrap_or_else(|| "Self".to_string()),
        _ => quote!(#ty).to_string().replace(' ', ""),
    }
}

/// Normalize destructuring / wildcard arguments (`(a, b): (i32, i32)` or `_: usize`)
/// into synthetic identifiers `__loggair_arg_N` in the outer signature and re-bind
/// the user's original pattern at the start of the body so `#[spy]` can borrow every parameter!
fn prepare_params(
    sig: &mut Signature,
    with_params: bool,
    cap_expr: &TokenStream2,
    multiline: bool,
) -> (Vec<TokenStream2>, TokenStream2) {
    let mut rebindings: Vec<TokenStream2> = Vec::new();
    let mut param_pieces: Vec<TokenStream2> = Vec::new();

    for (idx, input) in sig.inputs.iter_mut().enumerate() {
        match input {
            FnArg::Receiver(_) => {
                // `self` / `&self` / `&mut self` is dropped from the parameter listing,
                // matching Python's `drop_first` on bound methods.
            }
            FnArg::Typed(PatType { pat, attrs, .. }) => {
                match pat.as_mut() {
                    Pat::Ident(PatIdent {
                        ident,
                        by_ref,
                        mutability,
                        subpat: None,
                        ..
                    }) => {
                        let display_name = ident.to_string();
                        if *mutability == Some(Token![mut](ident.span())) || by_ref.is_some() {
                            // Strip `mut` / `ref` from outer signature and rebind inside body
                            // so `#[spy]` borrows cleanly before move/mutation.
                            let orig_ident = ident.clone();
                            let synth = format_ident!("__loggair_arg_{idx}", span = ident.span());
                            let m = *mutability;
                            let r = *by_ref;
                            *mutability = None;
                            *by_ref = None;
                            *ident = synth.clone();
                            rebindings.push(quote! { let #r #m #orig_ident = #synth; });
                            if with_params {
                                param_pieces.push(quote! {
                                    {
                                        use ::loggair::__private::{SpyTier1 as _, SpyTier2 as _, SpyTier3 as _};
                                        let __rendered = (&&::loggair::__private::SpyWrap(&#synth))
                                            .__loggair_spy_render(#multiline);
                                        ::std::format!(
                                            "{}={}",
                                            #display_name,
                                            ::loggair::__private::apply_cap(__rendered, #cap_expr)
                                        )
                                    }
                                });
                            }
                        } else if with_params {
                            let id = ident.clone();
                            param_pieces.push(quote! {
                                {
                                    use ::loggair::__private::{SpyTier1 as _, SpyTier2 as _, SpyTier3 as _};
                                    let __rendered = (&&::loggair::__private::SpyWrap(&#id))
                                        .__loggair_spy_render(#multiline);
                                    ::std::format!(
                                        "{}={}",
                                        #display_name,
                                        ::loggair::__private::apply_cap(__rendered, #cap_expr)
                                    )
                                }
                            });
                        }
                    }
                    other_pat => {
                        let orig_pat = other_pat.clone();
                        let pat_label = quote!(#orig_pat).to_string();
                        let synth = format_ident!("__loggair_arg_{idx}");
                        **pat = Pat::Ident(PatIdent {
                            attrs: std::mem::take(attrs),
                            by_ref: None,
                            mutability: None,
                            ident: synth.clone(),
                            subpat: None,
                        });
                        rebindings.push(quote! { let #orig_pat = #synth; });
                        if with_params {
                            param_pieces.push(quote! {
                                {
                                    use ::loggair::__private::{SpyTier1 as _, SpyTier2 as _, SpyTier3 as _};
                                    let __rendered = (&&::loggair::__private::SpyWrap(&#synth))
                                        .__loggair_spy_render(#multiline);
                                    ::std::format!(
                                        "{}={}",
                                        #pat_label,
                                        ::loggair::__private::apply_cap(__rendered, #cap_expr)
                                    )
                                }
                            });
                        }
                    }
                }
            }
        }
    }

    let params_expr = if !with_params || param_pieces.is_empty() {
        quote! { ::std::string::String::new() }
    } else {
        quote! {
            {
                let __parts: &[::std::string::String] = &[ #(#param_pieces),* ];
                __parts.join(", ")
            }
        }
    };

    (rebindings, params_expr)
}

fn has_skip_marker(attrs: &mut Vec<Attribute>) -> bool {
    let mut skipped = false;
    attrs.retain(|attr| {
        if attr.path().is_ident("track") || attr.path().is_ident("spy") {
            if let Ok(parsed) = attr.parse_args::<TraceAttr>() {
                if parsed.skip {
                    skipped = true;
                    return false;
                }
            }
        }
        true
    });
    skipped
}

fn has_track_caller(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|a| a.path().is_ident("track_caller"))
}

fn wrap_fn_parts(
    attrs: &mut Vec<Attribute>,
    sig: &mut Signature,
    block: &syn::Block,
    qualname: &str,
    with_params: bool,
    trace_attr: &TraceAttr,
) -> syn::Result<syn::Block> {
    if sig.constness.is_some() {
        return Err(syn::Error::new_spanned(
            sig.constness,
            "loggair: cannot trace a `const fn` (compile-time evaluation cannot emit runtime logs)",
        ));
    }

    let fn_span = sig.ident.span();
    let def_file = quote_spanned!(fn_span=> ::core::file!());
    let def_line = quote_spanned!(fn_span=> ::core::line!());
    let level_ts = resolve_level_tokens(trace_attr, fn_span)?;
    let timing = trace_attr.timing.unwrap_or(true);
    let multiline = trace_attr.multiline.unwrap_or(false);
    let cap_expr = match &trace_attr.cap {
        Some(expr) => quote! { ::core::option::Option::Some(#expr) },
        None => quote! { ::core::option::Option::None },
    };

    let fn_name_str = sig.ident.to_string();
    let is_async = sig.asyncness.is_some();

    let (rebindings, params_expr) = prepare_params(sig, with_params, &cap_expr, multiline);
    let stmts = &block.stmts;

    if !is_async && !has_track_caller(attrs) {
        attrs.push(syn::parse_quote!(#[track_caller]));
    }

    let new_block: syn::Block = if is_async {
        syn::parse_quote!({
            static __LOGGAIR_GEN: ::core::sync::atomic::AtomicU64 =
                ::core::sync::atomic::AtomicU64::new(0);
            static __LOGGAIR_THRESH: ::core::sync::atomic::AtomicU8 =
                ::core::sync::atomic::AtomicU8::new(255);

            let __loggair_enabled = ::loggair::__private::is_trace_enabled(
                #level_ts,
                ::core::module_path!(),
                &__LOGGAIR_GEN,
                &__LOGGAIR_THRESH,
            );
            let __loggair_params = if __loggair_enabled {
                #params_expr
            } else {
                ::std::string::String::new()
            };
            let __loggair_caller = ::core::panic::Location::caller();

            let __loggair_fut = async move {
                #(#rebindings)*
                #(#stmts)*
            };

            if !__loggair_enabled {
                __loggair_fut.await
            } else {
                const __LOGGAIR_SITE: ::loggair::__private::TraceSite = ::loggair::__private::TraceSite {
                    module: ::core::module_path!(),
                    function: #fn_name_str,
                    qualname: #qualname,
                    file: #def_file,
                    line: #def_line,
                };
                ::loggair::__private::TracedFuture::new(
                    __loggair_fut,
                    __LOGGAIR_SITE,
                    #level_ts,
                    #timing,
                    __loggair_params,
                    __loggair_caller,
                )
                .await
            }
        })
    } else {
        syn::parse_quote!({
            static __LOGGAIR_GEN: ::core::sync::atomic::AtomicU64 =
                ::core::sync::atomic::AtomicU64::new(0);
            static __LOGGAIR_THRESH: ::core::sync::atomic::AtomicU8 =
                ::core::sync::atomic::AtomicU8::new(255);

            let __loggair_enabled = ::loggair::__private::is_trace_enabled(
                #level_ts,
                ::core::module_path!(),
                &__LOGGAIR_GEN,
                &__LOGGAIR_THRESH,
            );

            if !__loggair_enabled {
                #(#rebindings)*
                #(#stmts)*
            } else {
                const __LOGGAIR_SITE: ::loggair::__private::TraceSite = ::loggair::__private::TraceSite {
                    module: ::core::module_path!(),
                    function: #fn_name_str,
                    qualname: #qualname,
                    file: #def_file,
                    line: #def_line,
                };
                let __loggair_caller = ::core::panic::Location::caller();
                let __loggair_params = #params_expr;
                let __loggair_guard = ::loggair::__private::SyncTraceGuard::enter(
                    __LOGGAIR_SITE,
                    #level_ts,
                    #timing,
                    &__loggair_params,
                    __loggair_caller,
                );
                let __loggair_res = (|| {
                    #(#rebindings)*
                    #(#stmts)*
                })();
                __loggair_guard.finish_ok();
                __loggair_res
            }
        })
    };

    Ok(new_block)
}

fn expand_item_fn(
    mut item_fn: ItemFn,
    with_params: bool,
    attr: &TraceAttr,
) -> syn::Result<TokenStream2> {
    if attr.skip {
        return Ok(quote!(#item_fn));
    }
    let qualname = item_fn.sig.ident.to_string();
    let new_block = wrap_fn_parts(
        &mut item_fn.attrs,
        &mut item_fn.sig,
        &item_fn.block,
        &qualname,
        with_params,
        attr,
    )?;
    *item_fn.block = new_block;
    Ok(quote!(#item_fn))
}

fn expand_item_impl(
    mut item_impl: ItemImpl,
    with_params: bool,
    attr: &TraceAttr,
) -> syn::Result<TokenStream2> {
    let type_name = type_display_name(&item_impl.self_ty);
    for impl_item in &mut item_impl.items {
        let ImplItem::Fn(ImplItemFn {
            attrs, sig, block, ..
        }) = impl_item
        else {
            continue;
        };

        if has_skip_marker(attrs) {
            continue;
        }
        // Skip `_`-prefixed private helpers and `const fn` methods, matching Python's class rule.
        let name_str = sig.ident.to_string();
        if name_str.starts_with('_') || sig.constness.is_some() {
            continue;
        }
        // Skip if already explicitly decorated with `#[track]` or `#[spy]`.
        if attrs
            .iter()
            .any(|a| a.path().is_ident("track") || a.path().is_ident("spy"))
        {
            continue;
        }

        let qualname = format!("{type_name}::{name_str}");
        let new_block = wrap_fn_parts(attrs, sig, block, &qualname, with_params, attr)?;
        *block = new_block;
    }
    Ok(quote!(#item_impl))
}

fn expand_entry(attr_ts: TokenStream, item_ts: TokenStream, with_params: bool) -> TokenStream {
    let trace_attr = parse_macro_input!(attr_ts as TraceAttr);
    if !with_params && (trace_attr.cap.is_some() || trace_attr.multiline.is_some()) {
        return syn::Error::new(
            proc_macro2::Span::call_site(),
            "loggair: `cap` and `multiline` apply only to `#[spy]`, not `#[track]`",
        )
        .to_compile_error()
        .into();
    }

    // Support both top-level items (`fn`, `impl`) and methods inside an `impl` block (`ImplItemFn`).
    if let Ok(item) = syn::parse::<Item>(item_ts.clone()) {
        let res = match item {
            Item::Fn(f) => expand_item_fn(f, with_params, &trace_attr),
            Item::Impl(imp) => expand_item_impl(imp, with_params, &trace_attr),
            other => Err(syn::Error::new_spanned(
                Ident::new("track", proc_macro2::Span::call_site()),
                format!(
                    "loggair: #[{}] applies to a `fn` or `impl` block, got unsupported item `{}`",
                    if with_params { "spy" } else { "track" },
                    quote!(#other)
                ),
            )),
        };
        return match res {
            Ok(ts) => ts.into(),
            Err(e) => e.to_compile_error().into(),
        };
    }

    let mut method = parse_macro_input!(item_ts as ImplItemFn);
    if trace_attr.skip {
        return quote!(#method).into();
    }
    let qualname = method.sig.ident.to_string();
    match wrap_fn_parts(
        &mut method.attrs,
        &mut method.sig,
        &method.block,
        &qualname,
        with_params,
        &trace_attr,
    ) {
        Ok(new_block) => {
            method.block = new_block;
            quote!(#method).into()
        }
        Err(e) => e.to_compile_error().into(),
    }
}

/// Log entry and exit of a function, `async fn`, method, or every non-`_` method of an `impl` block.
#[proc_macro_attribute]
pub fn track(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand_entry(attr, item, false)
}

/// [`track`], plus rendered parameter values on the entry line (`SpyRender` YAML -> `Debug` -> `<Type>`).
#[proc_macro_attribute]
pub fn spy(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand_entry(attr, item, true)
}
