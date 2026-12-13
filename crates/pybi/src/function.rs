//! `#[native]` on a function: `name::PY`, `name::JS`, `name::SCHEMA` and `name::EXPORT` beside it.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::ext::IdentExt;
use syn::{ItemFn, LitStr};

use crate::bind::{Params, Returns, Target};
use crate::options::{Options, Scope, doc};
use crate::{Language, Policy, scalar, schema};

pub fn expand(options: TokenStream, function: &ItemFn) -> syn::Result<TokenStream> {
    let options = Options::parse(options, Scope::Function)?;
    let sig = &function.sig;
    let name = &sig.ident;
    let exports = options.names(&name.unraw().to_string(), name.span(), None)?;
    let params = Params::parse(sig, false)?;
    let policy = options.policy.unwrap_or(Policy::Coerce);
    let selected = (exports.py.is_some(), exports.js.is_some());
    let typed = scalar::TypedEntry::plan(sig, &params, &options, selected)?;
    let raw_doc = doc(&function.attrs);
    let text = raw_doc.as_deref().unwrap_or_default();
    let define = |lang: Language, export: &LitStr| {
        let entry = params.entry(lang, Target::Function(name), policy, Returns::Value);
        let attach = typed
            .as_ref()
            .map(|typed| typed.attach(lang, &params.args()));
        let (constant, extra) = match lang {
            Language::Python => {
                let signature = params.signature(Some("$module"));
                let doc = format!("{}{signature}\n--\n\n{text}", export.value());
                (format_ident!("PY"), quote!(.with_doc(#doc)))
            }
            Language::JavaScript => {
                let length = params.required();
                (format_ident!("JS"), quote!(.with_js_length(#length)))
            }
        };
        quote! {
            /// The definition to register in this language's method table.
            pub const #constant: ::vm::binding::MethodDef =
                ::vm::binding::MethodDef::method(#export, #entry) #extra #attach;
        }
    };
    let py = exports
        .py
        .as_ref()
        .map(|export| define(Language::Python, export));
    let js = exports
        .js
        .as_ref()
        .map(|export| define(Language::JavaScript, export));
    let typed_decl = typed.as_ref().map(|typed| typed.declare(name, selected));

    let py_name_opt = exports.py.as_ref().map_or_else(
        || quote!(::core::option::Option::None),
        |lit| quote!(::core::option::Option::Some(#lit)),
    );
    let js_name_opt = exports.js.as_ref().map_or_else(
        || quote!(::core::option::Option::None),
        |lit| quote!(::core::option::Option::Some(#lit)),
    );
    let doc_opt = raw_doc.as_deref().map_or_else(
        || quote!(::core::option::Option::None),
        |d| quote!(::core::option::Option::Some(#d)),
    );
    let param_schemas = params.param_schemas(None);
    let ret_schema = schema::return_type_ref(&sig.output, None);
    let export_py = if exports.py.is_some() {
        quote!(::core::option::Option::Some(PY))
    } else {
        quote!(::core::option::Option::None)
    };
    let export_js = if exports.js.is_some() {
        quote!(::core::option::Option::Some(JS))
    } else {
        quote!(::core::option::Option::None)
    };

    let cfg = function
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident("cfg"));
    let vis = &function.vis;
    Ok(quote! {
        #function
        #(#cfg)*
        /// Native definitions, schema and combined export of this function.
        #vis mod #name {
            #typed_decl
            #py
            #js

            /// Compile-time declaration schema of this function.
            #[allow(dead_code, reason = "schemas are consumed by exports and declaration generators")]
            pub const SCHEMA: ::vm::binding::FnSchema = ::vm::binding::FnSchema {
                py_name: #py_name_opt,
                js_name: #js_name_opt,
                doc: #doc_opt,
                params: &[#(#param_schemas),*],
                ret: #ret_schema,
                method: false,
                static_method: false,
            };

            /// Combined Python and JavaScript export for `exports![...]`.
            #[allow(dead_code, reason = "callers may use `PY`/`JS` directly or `exports![...]`")]
            pub const EXPORT: ::vm::binding::Export = ::vm::binding::Export::Function {
                py: #export_py,
                js: #export_js,
                schema: ::core::option::Option::Some(&SCHEMA),
            };
        }
    })
}
