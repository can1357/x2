//! `#[native]` on a function: the definitions `name::PY` and `name::JS` beside it.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::ext::IdentExt;
use syn::{ItemFn, LitStr};

use crate::bind::{Params, Returns, Target};
use crate::options::{Options, Scope, doc};
use crate::{Language, Policy, scalar};

pub fn expand(options: TokenStream, function: &ItemFn) -> syn::Result<TokenStream> {
    let options = Options::parse(options, Scope::Function)?;
    let sig = &function.sig;
    let name = &sig.ident;
    let exports = options.names(&name.unraw().to_string(), name.span(), None)?;
    let params = Params::parse(sig, false)?;
    let policy = options.policy.unwrap_or(Policy::Coerce);
    let machine = options
        .pure
        .then(|| scalar::Machine::parse(sig))
        .transpose()?;
    let text = doc(&function.attrs).unwrap_or_default();
    let define = |lang: Language, export: &LitStr| {
        let entry = params.entry(lang, Target::Function(name), policy, Returns::Value);
        let typed = machine
            .as_ref()
            .map(|machine| machine.attach(lang, &params.args()));
        let (constant, extra) = match lang {
            Language::Python => {
                let signature = params.signature(Some("$module"));
                let doc = format!("{}{signature}\n--\n\n{text}", export.value());
                (format_ident!("PY"), quote!(.with_doc(#doc)))
            }
            Language::JavaScript => {
                let length = params.count();
                (format_ident!("JS"), quote!(.with_js_length(#length)))
            }
        };
        quote! {
            /// The definition to register in this language's method table.
            pub const #constant: ::vm::binding::MethodDef =
                ::vm::binding::MethodDef::method(#export, #entry) #extra #typed;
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
    let machine = machine.as_ref().map(|machine| machine.declare(name));
    let cfg = function
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident("cfg"));
    let vis = &function.vis;
    Ok(quote! {
        #function
        #(#cfg)*
        /// Native definitions of the function, one per language it is exported to.
        #vis mod #name {
            #machine
            #py
            #js
        }
    })
}
