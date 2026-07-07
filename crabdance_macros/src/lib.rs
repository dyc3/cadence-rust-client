//! Procedural macros for authoring Cadence workflows and activities with
//! Crabdance.
//!
//! This crate provides three macros:
//!
//! - [`macro@workflow`] — turn an `async fn` into a registrable workflow.
//! - [`macro@activity`] — turn an `async fn` into a registrable activity.
//! - [`call_activity`] — invoke a typed activity from workflow code by name.
//!
//! You normally do **not** depend on this crate directly. The macros are
//! re-exported where they are used: [`#[workflow]`](macro@workflow) and
//! [`call_activity!`](call_activity) through `crabdance_workflow`,
//! [`#[activity]`](macro@activity) through `crabdance_activity`, and all three
//! through the `crabdance` umbrella crate (and its `prelude`).
//!
//! # Expansion targets `crabdance` paths
//!
//! Each macro expands to code that refers to items by absolute path — either
//! `::crabdance::…` (when compiled from a crate that depends on the `crabdance`
//! umbrella) or `::crate::…` (when compiled inside `crabdance` itself). The exact
//! root is resolved at expansion time via `proc-macro-crate`. The practical
//! consequence: the macros only compile from a crate that depends on `crabdance`
//! (or the relevant member crates), so they cannot be used from within those
//! crates' own `examples/`. Runnable, macro-based examples live in the separate
//! `crabdance_examples` crate.

use proc_macro::TokenStream;
use proc_macro_crate::{crate_name, FoundCrate};
use quote::{format_ident, quote, ToTokens};
use syn::parse::{Parse, ParseStream, Parser};
use syn::punctuated::Punctuated;
use syn::{parse_macro_input, Expr, FnArg, Ident, ItemFn, Lit, Meta, Pat, PatType, Token, Type};

fn parse_name_argument(args: TokenStream) -> syn::Result<Option<String>> {
    if args.is_empty() {
        return Ok(None);
    }

    let parser = Punctuated::<Meta, Token![,]>::parse_terminated;
    let args = parser.parse(args)?;
    let mut name = None;
    for arg in args {
        // Reject anything that is not `key = value`, e.g. a bare `#[workflow(foo)]`.
        let Meta::NameValue(meta) = arg else {
            return Err(syn::Error::new_spanned(arg, "expected `name = \"...\"`"));
        };

        // Reject unrecognized keys (e.g. a typo'd `#[workflow(nmae = "x")]`)
        // instead of silently ignoring them.
        if !meta.path.is_ident("name") {
            return Err(syn::Error::new_spanned(
                &meta.path,
                format!(
                    "unrecognized attribute key `{}`, expected `name`",
                    meta.path.to_token_stream()
                ),
            ));
        }

        // Reject non-string `name` values (e.g. `#[workflow(name = 42)]`).
        let Expr::Lit(expr_lit) = &meta.value else {
            return Err(syn::Error::new_spanned(
                &meta.value,
                "`name` must be a string literal",
            ));
        };
        let Lit::Str(value) = &expr_lit.lit else {
            return Err(syn::Error::new_spanned(
                &expr_lit.lit,
                "`name` must be a string literal",
            ));
        };
        name = Some(value.value());
    }
    Ok(name)
}

fn crabdance_crate_ident() -> Ident {
    match crate_name("crabdance") {
        Ok(FoundCrate::Itself) => format_ident!("crate"),
        Ok(FoundCrate::Name(name)) => format_ident!("{}", name),
        Err(_) => format_ident!("crabdance"),
    }
}

/// Mark an `async fn` as a workflow and generate a registry helper for it.
///
/// # Attribute arguments
///
/// - `name = "..."` — the workflow type name registered with Cadence and used to
///   start it. Defaults to the function's name when omitted.
///
/// # Function signature
///
/// The first argument is the injected `ctx`: a `WorkflowContext` (by value or by
/// reference). Any middle arguments are typed **resource guards** — each is
/// resolved from the worker's resource set through
/// [`FromResources`](https://docs.rs/crabdance_core/latest/crabdance_core/trait.FromResources.html)
/// before the body runs. The final argument (if present beyond `ctx`) is the
/// workflow **input**,
/// decoded from the incoming payload with the configured data converter; the
/// return `Ok` value is encoded back the same way.
///
/// # Generated helper
///
/// Expands to a `<fn>_cadence` module exposing `NAME` (the registered name) and
/// `register(&dyn Registry)`, which registers the workflow implementation:
///
/// ```ignore
/// use crabdance::macros::workflow;
/// use crabdance::workflow::WorkflowContext;
///
/// #[workflow(name = "welcome_flow")]
/// async fn welcome_flow(ctx: WorkflowContext, input: String) -> Result<(), crabdance::worker::WorkflowError> {
///     println!("Hello {}", input);
///     Ok(())
/// }
///
/// fn register_all(registry: &dyn crabdance::worker::Registry) {
///     welcome_flow_cadence::register(registry);
/// }
/// ```
#[proc_macro_attribute]
pub fn workflow(args: TokenStream, input: TokenStream) -> TokenStream {
    let crabdance = crabdance_crate_ident();
    let name_value = match parse_name_argument(args) {
        Ok(value) => value,
        Err(err) => return err.to_compile_error().into(),
    };

    let item = parse_macro_input!(input as ItemFn);
    let vis = &item.vis;
    let sig = &item.sig;
    let block = &item.block;
    let ident = &sig.ident;
    let wrapper_ident = format_ident!("__CadenceWorkflow_{}", ident);
    let module_ident = format_ident!("{}_cadence", ident);
    let name_literal = name_value.unwrap_or_else(|| ident.to_string());

    let args = match extract_fn_args(sig) {
        Ok(args) => args,
        Err(err) => return err.to_compile_error().into(),
    };

    let ctx_ident = match args.ctx_ident {
        Some(id) => id,
        None => {
            return syn::Error::new_spanned(
                sig,
                "workflow function must accept a context argument",
            )
            .to_compile_error()
            .into();
        }
    };

    let call_args = args.call_args.clone();
    let ctx_binding = if args.ctx_by_ref {
        quote! { &ctx }
    } else {
        quote! { ctx }
    };

    let guard_bindings = args.guard_args.iter().map(|arg| {
        let name = &arg.ident;
        let ty = &arg.ty;
        quote! {
            let #name = <#ty as ::#crabdance::core::FromResources>::get(
                #ctx_ident
                    .resource_context()
                    .ok_or_else(|| {
                        ::#crabdance::worker::registry::WorkflowError::execution_failed(
                            "resources not configured",
                        )
                    })?
            )
            .await
            .map_err(::#crabdance::worker::registry::WorkflowError::execution_failed_error)?;
        }
    });

    let input_decode = args.input_arg.as_ref().map(|_| {
        quote! {
            let input_data = input.ok_or_else(|| {
                ::#crabdance::worker::registry::WorkflowError::execution_failed("Missing input")
            })?;
            let decoded = __cadence_converter.decode(&input_data)
                .map_err(::#crabdance::worker::registry::WorkflowError::execution_failed_error)?;
        }
    });

    let input_binding = args.input_arg.as_ref().map(|input| {
        let name = &input.ident;
        quote! {
            let #name = decoded;
        }
    });

    let expanded = quote! {
        #vis #sig #block

        #[derive(Clone)]
        #[allow(non_camel_case_types)]
        #vis struct #wrapper_ident;

        impl ::#crabdance::worker::registry::Workflow for #wrapper_ident {
            fn execute(
                &self,
                ctx: ::#crabdance::workflow::WorkflowContext,
                input: Option<Vec<u8>>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>, ::#crabdance::worker::registry::WorkflowError>> + Send>> {
                Box::pin(async move {
                    #[allow(unused_imports)]
                    use ::#crabdance::core::DataConverterExt as _;
                    // Capture the configured converter before `ctx` may be moved
                    // into the workflow's own binding below.
                    let __cadence_converter = ctx.converter_arc();
                    let #ctx_ident = #ctx_binding;
                    #input_decode
                    #(#guard_bindings)*
                    #input_binding
                    let output = #ident(#(#call_args),*).await?;
                    __cadence_converter.encode(&output)
                        .map_err(::#crabdance::worker::registry::WorkflowError::execution_failed_error)
                })
            }
        }

        #vis mod #module_ident {
            pub const NAME: &str = #name_literal;

            pub fn register(registry: &dyn ::#crabdance::worker::registry::Registry) {
                registry.register_workflow(NAME, Box::new(super::#wrapper_ident));
            }
        }
    };

    expanded.into()
}

/// Mark an `async fn` as an activity and generate a registry helper for it.
///
/// # Attribute arguments
///
/// - `name = "..."` — the activity type name registered with Cadence and used by
///   [`call_activity!`](call_activity). Defaults to the function's name when
///   omitted.
///
/// # Function signature
///
/// The first argument is the injected `ctx`, an
/// [`&ActivityContext`](https://docs.rs/crabdance_activity/latest/crabdance_activity/context/struct.ActivityContext.html)
/// (activities always take the context by reference). Any middle arguments are
/// typed **resource guards** resolved from the worker's resource set through
/// [`FromResources`](https://docs.rs/crabdance_core/latest/crabdance_core/trait.FromResources.html).
/// The final argument (if present beyond `ctx`) is the activity **input**, decoded
/// from the incoming payload with the configured data converter; the return `Ok`
/// value is encoded back the same way.
///
/// # Generated helper
///
/// Expands to a `<fn>_cadence` module exposing `NAME` and
/// `register(&dyn Registry)`, which registers the activity implementation:
///
/// ```ignore
/// use crabdance::activity::ActivityContext;
/// use crabdance::macros::activity;
///
/// #[activity(name = "send_email")]
/// async fn send_email(_ctx: &ActivityContext, input: String) -> Result<(), crabdance::worker::ActivityError> {
///     println!("Send {}", input);
///     Ok(())
/// }
///
/// fn register_all(registry: &dyn crabdance::worker::Registry) {
///     send_email_cadence::register(registry);
/// }
/// ```
#[proc_macro_attribute]
pub fn activity(args: TokenStream, input: TokenStream) -> TokenStream {
    let crabdance = crabdance_crate_ident();
    let name_value = match parse_name_argument(args) {
        Ok(value) => value,
        Err(err) => return err.to_compile_error().into(),
    };

    let item = parse_macro_input!(input as ItemFn);
    let vis = &item.vis;
    let sig = &item.sig;
    let block = &item.block;
    let ident = &sig.ident;
    let wrapper_ident = format_ident!("__CadenceActivity_{}", ident);
    let module_ident = format_ident!("{}_cadence", ident);
    let name_literal = name_value.unwrap_or_else(|| ident.to_string());

    let args = match extract_fn_args(sig) {
        Ok(args) => args,
        Err(err) => return err.to_compile_error().into(),
    };

    let ctx_ident = match args.ctx_ident {
        Some(id) => id,
        None => {
            return syn::Error::new_spanned(
                sig,
                "activity function must accept a context argument",
            )
            .to_compile_error()
            .into();
        }
    };

    let call_args = args.call_args.clone();
    let ctx_binding = if args.ctx_by_ref {
        quote! { &ctx }
    } else {
        quote! { ctx }
    };

    let guard_bindings = args.guard_args.iter().map(|arg| {
        let name = &arg.ident;
        let ty = &arg.ty;
        quote! {
            let #name = <#ty as ::#crabdance::core::FromResources>::get(
                #ctx_ident
                    .resource_context()
                    .ok_or_else(|| ::#crabdance::worker::registry::ActivityError::retryable("resources not configured"))?
            )
            .await
            .map_err(::#crabdance::worker::registry::ActivityError::execution_failed_error)?;
        }
    });

    let input_decode = args.input_arg.as_ref().map(|_| {
        quote! {
            let input_data = input.ok_or_else(|| {
                ::#crabdance::worker::registry::ActivityError::execution_failed("Missing input")
            })?;
            let decoded = __cadence_converter.decode(&input_data)
                .map_err(::#crabdance::worker::registry::ActivityError::execution_failed_error)?;
        }
    });

    let input_binding = args.input_arg.as_ref().map(|input| {
        let name = &input.ident;
        quote! {
            let #name = decoded;
        }
    });

    let expanded = quote! {
        #vis #sig #block

        #[derive(Clone)]
        #[allow(non_camel_case_types)]
        #vis struct #wrapper_ident;

        impl ::#crabdance::worker::registry::Activity for #wrapper_ident {
            fn execute(
                &self,
                ctx: &::#crabdance::activity::ActivityContext,
                input: Option<Vec<u8>>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>, ::#crabdance::worker::registry::ActivityError>> + Send>> {
                let ctx = ctx.clone();
                Box::pin(async move {
                    #[allow(unused_imports)]
                    use ::#crabdance::core::DataConverterExt as _;
                    let __cadence_converter = ctx.converter_arc();
                    let #ctx_ident = #ctx_binding;
                    #input_decode
                    #(#guard_bindings)*
                    #input_binding
                    let output = #ident(#(#call_args),*).await?;
                    __cadence_converter.encode(&output)
                        .map_err(::#crabdance::worker::registry::ActivityError::execution_failed_error)
                })
            }
        }

        #vis mod #module_ident {
            pub const NAME: &str = #name_literal;

            pub fn register(registry: &dyn ::#crabdance::worker::registry::Registry) {
                registry.register_activity(NAME, Box::new(super::#wrapper_ident));
            }
        }
    };

    expanded.into()
}

/// Schedule a typed activity from workflow code, identified by the function that
/// was annotated with [`#[activity]`](macro@activity).
///
/// # Syntax
///
/// ```text
/// call_activity!(ctx, activity_fn, payload, options)
/// ```
///
/// - `ctx` — the workflow context to schedule through.
/// - `activity_fn` — the path to the `#[activity]`-annotated function; the macro
///   rewrites it to the generated `<fn>_cadence::NAME` so the correct registered
///   activity type name is used.
/// - `payload` — the activity input, encoded with the configured data converter.
/// - `options` — an [`ActivityOptions`](https://docs.rs/crabdance_core/latest/crabdance_core/struct.ActivityOptions.html)
///   value (task list, timeouts, retry policy).
///
/// It expands to an `async` block that encodes the payload, calls
/// `ctx.execute_activity(...)`, and decodes the result — so `.await?` it and bind
/// the result to a typed variable to drive decoding:
///
/// ```ignore
/// use crabdance::macros::call_activity;
/// use crabdance::workflow::WorkflowContext;
///
/// async fn run(ctx: WorkflowContext) -> Result<(), crabdance::worker::WorkflowError> {
///     let options = crabdance::core::ActivityOptions::default();
///     let _: () = call_activity!(ctx, send_email, "hello".to_string(), options).await?;
///     Ok(())
/// }
/// ```
#[proc_macro]
pub fn call_activity(input: TokenStream) -> TokenStream {
    let crabdance = crabdance_crate_ident();
    let args = parse_macro_input!(input as CallActivityArgs);
    let ctx = args.ctx;
    let payload = args.payload;
    let options = args.options;
    let mut name_path = args.activity.clone();
    if let Some(segment) = name_path.segments.last_mut() {
        segment.ident = format_ident!("{}_cadence", segment.ident);
    }
    name_path
        .segments
        .push(syn::PathSegment::from(format_ident!("NAME")));

    let expanded = quote! {
        async {
            #[allow(unused_imports)]
            use ::#crabdance::core::DataConverterExt as _;
            let __cadence_converter = #ctx.converter_arc();
            let bytes = __cadence_converter.encode(&#payload)
                .map_err(::#crabdance::workflow::WorkflowError::execution_failed_error)?;
            let result_bytes = #ctx
                .execute_activity(
                    #name_path,
                    Some(bytes),
                    #options,
                )
                .await?;
            __cadence_converter.decode(&result_bytes)
                .map_err(::#crabdance::workflow::WorkflowError::execution_failed_error)
        }
    };

    expanded.into()
}

struct CallActivityArgs {
    ctx: Expr,
    activity: syn::Path,
    payload: Expr,
    options: Expr,
}

struct FunctionArgs {
    ctx_ident: Option<Ident>,
    ctx_by_ref: bool,
    guard_args: Vec<ArgBinding>,
    input_arg: Option<ArgBinding>,
    call_args: Vec<Ident>,
}

#[derive(Clone)]
struct ArgBinding {
    ident: Ident,
    ty: Type,
}

fn extract_fn_args(sig: &syn::Signature) -> syn::Result<FunctionArgs> {
    let mut ctx_ident = None;
    let mut ctx_by_ref = false;
    let mut guard_args = Vec::new();
    let mut input_arg = None;
    let mut call_args = Vec::new();

    for (index, arg) in sig.inputs.iter().enumerate() {
        let FnArg::Typed(PatType { pat, ty, .. }) = arg else {
            return Err(syn::Error::new_spanned(arg, "expected a typed argument"));
        };

        let Pat::Ident(pat_ident) = pat.as_ref() else {
            return Err(syn::Error::new_spanned(
                pat,
                "expected an identifier argument",
            ));
        };

        let ident = pat_ident.ident.clone();
        if index == 0 {
            if let Type::Reference(_) = &**ty {
                ctx_by_ref = true;
            }
            ctx_ident = Some(ident.clone());
            call_args.push(ident);
            continue;
        }

        guard_args.push(ArgBinding {
            ident: ident.clone(),
            ty: *ty.clone(),
        });
        call_args.push(ident);
    }

    if let Some(last_guard) = guard_args.pop() {
        input_arg = Some(last_guard);
    }

    Ok(FunctionArgs {
        ctx_ident,
        ctx_by_ref,
        guard_args,
        input_arg,
        call_args,
    })
}

impl Parse for CallActivityArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let ctx: Expr = input.parse()?;
        input.parse::<Token![,]>()?;
        let activity: syn::Path = input.parse()?;
        input.parse::<Token![,]>()?;
        let payload: Expr = input.parse()?;
        input.parse::<Token![,]>()?;
        let options: Expr = input.parse()?;

        Ok(Self {
            ctx,
            activity,
            payload,
            options,
        })
    }
}
