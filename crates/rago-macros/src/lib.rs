use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::{format_ident, quote};
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{
    Attribute, Expr, ExprLit, FnArg, Ident, ItemFn, Lit, LitStr, Meta, Pat, PatType, Token, Type,
    parse_macro_input,
};

struct ToolAttrArgs {
    name: Option<String>,
    struct_name: Option<Ident>,
    capabilities: Vec<proc_macro2::TokenStream>,
    taint: Option<proc_macro2::TokenStream>,
}

impl Parse for ToolAttrArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut name = None;
        let mut struct_name = None;
        let mut capabilities = Vec::new();
        let mut taint = None;

        let metas = Punctuated::<Meta, Token![,]>::parse_terminated(input)?;
        for meta in metas {
            match meta {
                Meta::NameValue(nv) => {
                    let key = nv
                        .path
                        .get_ident()
                        .ok_or_else(|| syn::Error::new_spanned(&nv.path, "expected identifier"))?
                        .to_string();

                    match key.as_str() {
                        "name" => {
                            let lit = expect_lit_str(&nv.value)?;
                            name = Some(lit.value());
                        }
                        "struct_name" => {
                            let lit = expect_lit_str(&nv.value)?;
                            struct_name = Some(Ident::new(&lit.value(), lit.span()));
                        }
                        "capability" => {
                            let lit = expect_lit_str(&nv.value)?;
                            capabilities.push(parse_capability(lit)?);
                        }
                        "taint" => {
                            let lit = expect_lit_str(&nv.value)?;
                            taint = Some(parse_taint(lit)?);
                        }
                        other => {
                            return Err(syn::Error::new_spanned(
                                &nv.path,
                                format!("unsupported #[tool] attribute '{other}'"),
                            ));
                        }
                    }
                }
                other => {
                    return Err(syn::Error::new_spanned(
                        other,
                        "expected `key = \"value\"` in #[tool(...)]",
                    ));
                }
            }
        }

        Ok(Self {
            name,
            struct_name,
            capabilities,
            taint,
        })
    }
}

fn expect_lit_str(expr: &Expr) -> syn::Result<&LitStr> {
    if let Expr::Lit(ExprLit {
        lit: Lit::Str(s), ..
    }) = expr
    {
        Ok(s)
    } else {
        Err(syn::Error::new_spanned(expr, "expected string literal"))
    }
}

fn parse_capability(lit: &LitStr) -> syn::Result<proc_macro2::TokenStream> {
    match lit.value().as_str() {
        "read_fs" => Ok(quote!(::rago_core::ToolCapability::ReadFs)),
        "write_fs" => Ok(quote!(::rago_core::ToolCapability::WriteFs)),
        "exec_shell" => Ok(quote!(::rago_core::ToolCapability::ExecShell)),
        "network" => Ok(quote!(::rago_core::ToolCapability::Network)),
        "external_write" => Ok(quote!(::rago_core::ToolCapability::ExternalWrite)),
        other => Err(syn::Error::new_spanned(
            lit,
            format!(
                "unknown capability '{other}'; expected one of read_fs, write_fs, exec_shell, network, external_write"
            ),
        )),
    }
}

fn parse_taint(lit: &LitStr) -> syn::Result<proc_macro2::TokenStream> {
    match lit.value().as_str() {
        "trusted" => Ok(quote!(::rago_core::TaintLevel::Trusted)),
        "external" => Ok(quote!(::rago_core::TaintLevel::External)),
        "untrusted" => Ok(quote!(::rago_core::TaintLevel::Untrusted)),
        other => Err(syn::Error::new_spanned(
            lit,
            format!("unknown taint '{other}'; expected one of trusted, external, untrusted"),
        )),
    }
}

fn extract_doc_string(attrs: &[Attribute]) -> String {
    let mut lines = Vec::new();
    for attr in attrs {
        if attr.path().is_ident("doc")
            && let Meta::NameValue(nv) = &attr.meta
            && let Expr::Lit(ExprLit {
                lit: Lit::Str(s), ..
            }) = &nv.value
        {
            lines.push(s.value().trim().to_string());
        }
    }
    lines.join("\n").trim().to_string()
}

fn extract_doc_attrs(attrs: &[Attribute]) -> Vec<Attribute> {
    attrs
        .iter()
        .filter(|a| a.path().is_ident("doc"))
        .cloned()
        .collect()
}

fn is_run_context_ref(ty: &Type) -> bool {
    if let Type::Reference(r) = ty
        && let Type::Path(tp) = r.elem.as_ref()
        && let Some(last) = tp.path.segments.last()
    {
        return last.ident == "RunContext";
    }
    false
}

fn to_pascal_case(snake: &str) -> String {
    let mut out = String::new();
    for part in snake.split('_').filter(|s| !s.is_empty()) {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            for c in first.to_uppercase() {
                out.push(c);
            }
            out.push_str(chars.as_str());
        }
    }
    if out.is_empty() {
        "Tool".to_string()
    } else {
        out
    }
}

/// Converts an `async fn` and its doc comments into a `rago_core::Tool` implementation
/// with an auto-generated `schemars::JsonSchema` parameter schema.
#[proc_macro_attribute]
pub fn tool(attr: TokenStream, item: TokenStream) -> TokenStream {
    let attr_args = parse_macro_input!(attr as ToolAttrArgs);
    let mut func = parse_macro_input!(item as ItemFn);

    match expand_tool(attr_args, &mut func) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

fn expand_tool(
    attr_args: ToolAttrArgs,
    func: &mut ItemFn,
) -> syn::Result<proc_macro2::TokenStream> {
    if func.sig.asyncness.is_none() {
        return Err(syn::Error::new_spanned(
            func.sig.fn_token,
            "#[tool] can only be applied to an `async fn`",
        ));
    }

    let vis = &func.vis;
    let fn_ident = &func.sig.ident;
    let fn_name_str = fn_ident.to_string();
    let tool_name = attr_args.name.unwrap_or_else(|| fn_name_str.clone());
    let description = extract_doc_string(&func.attrs);

    let struct_ident = attr_args
        .struct_name
        .unwrap_or_else(|| Ident::new(&to_pascal_case(&fn_name_str), Span::call_site()));
    let args_struct_ident = format_ident!("__RagoToolArgs_{}", struct_ident);

    let mut has_ctx = false;
    let mut field_defs = Vec::new();
    let mut field_idents = Vec::new();

    for (idx, input) in func.sig.inputs.iter_mut().enumerate() {
        let PatType { attrs, pat, ty, .. } = match input {
            FnArg::Typed(pt) => pt,
            FnArg::Receiver(r) => {
                return Err(syn::Error::new_spanned(
                    r,
                    "#[tool] functions cannot take `self`",
                ));
            }
        };

        if idx == 0 && is_run_context_ref(ty) {
            has_ctx = true;
            continue;
        }

        let ident = match pat.as_ref() {
            Pat::Ident(pi) => pi.ident.clone(),
            other => {
                return Err(syn::Error::new_spanned(
                    other,
                    "#[tool] parameters must be simple identifiers",
                ));
            }
        };

        let doc_attrs = extract_doc_attrs(attrs);
        // Strip doc attributes from function parameter so rustc does not warn on fn params.
        attrs.retain(|a| !a.path().is_ident("doc"));

        field_defs.push(quote! {
            #(#doc_attrs)*
            pub #ident: #ty
        });
        field_idents.push(ident);
    }

    let capabilities = attr_args.capabilities;
    let default_taint = attr_args
        .taint
        .unwrap_or_else(|| quote!(::rago_core::TaintLevel::Trusted));

    let call_expr = if has_ctx {
        quote! { #fn_ident(ctx, #(parsed.#field_idents),*).await }
    } else {
        quote! { #fn_ident(#(parsed.#field_idents),*).await }
    };

    let parse_args_stmt = if field_idents.is_empty() {
        quote! {
            let _ = args;
        }
    } else {
        quote! {
            let parsed: #args_struct_ident = ::serde_json::from_value(args).map_err(|err| {
                ::rago_core::RagoError::InvalidToolArgs {
                    tool: #tool_name.to_string(),
                    reason: err.to_string(),
                }
            })?;
        }
    };

    let expanded = quote! {
        #func

        #[allow(non_camel_case_types, dead_code)]
        #[derive(::serde::Deserialize, ::schemars::JsonSchema)]
        struct #args_struct_ident {
            #(#field_defs,)*
        }

        #[derive(Debug, Default, Clone, Copy)]
        #vis struct #struct_ident;

        #[::rago_core::async_trait_reexport::async_trait]
        impl ::rago_core::Tool for #struct_ident {
            fn definition(&self) -> ::rago_core::ToolDefinition {
                let schema = ::schemars::schema_for!(#args_struct_ident);
                let schema_value = ::serde_json::to_value(&schema)
                    .unwrap_or_else(|_| ::serde_json::json!({ "type": "object", "properties": {} }));
                ::rago_core::ToolDefinition {
                    name: #tool_name.to_string(),
                    description: #description.to_string(),
                    parameters_schema: schema_value,
                    capabilities: vec![#(#capabilities),*],
                    default_taint: #default_taint,
                }
            }

            async fn execute(
                &self,
                ctx: &::rago_core::RunContext,
                args: ::serde_json::Value,
            ) -> ::core::result::Result<::rago_core::ToolOutput, ::rago_core::RagoError> {
                #parse_args_stmt
                let mut output: ::rago_core::ToolOutput = (#call_expr)?.into();
                let configured_taint = #default_taint;
                if configured_taint > output.taint {
                    output.taint = configured_taint;
                }
                Ok(output)
            }
        }
    };

    Ok(expanded)
}
