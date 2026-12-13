//! `#[derive(IntoReturn)]` for plain report structs (E8).
//!
//! Generates `impl<L: Language> IntoReturn<L>` building a Python `dict` or JavaScript plain
//! object with one `Object::set` per field. Field names convert to camelCase in JavaScript;
//! `#[native(rename = "...")]` overrides the key name (e.g. for Rust keywords such as `loop`),
//! and `#[native(skip)]` omits a field.

use proc_macro2::TokenStream;
use quote::quote;
use syn::ext::IdentExt;
use syn::{Data, DeriveInput, Error, Fields, LitStr, Meta};

pub fn expand(input: &DeriveInput) -> syn::Result<TokenStream> {
    let name = &input.ident;
    let Data::Struct(data) = &input.data else {
        return Err(Error::new_spanned(
            name,
            "`#[derive(IntoReturn)]` applies to structs with named fields",
        ));
    };
    let Fields::Named(fields) = &data.fields else {
        return Err(Error::new_spanned(
            name,
            "`#[derive(IntoReturn)]` requires a struct with named fields",
        ));
    };

    let mut sets = Vec::with_capacity(fields.named.len());
    for field in &fields.named {
        let ident = field.ident.as_ref().expect("named field");
        let mut rename: Option<LitStr> = None;
        let mut skip = false;
        for attr in &field.attrs {
            if !attr.path().is_ident("native") {
                continue;
            }
            let Meta::List(list) = &attr.meta else {
                return Err(Error::new_spanned(
                    attr,
                    "expected `#[native(rename = \"...\")]` or `#[native(skip)]`",
                ));
            };
            list.parse_nested_meta(|meta| {
                if meta.path.is_ident("rename") {
                    if rename.is_some() {
                        return Err(meta.error("`rename` given more than once"));
                    }
                    rename = Some(meta.value()?.parse()?);
                    Ok(())
                } else if meta.path.is_ident("skip") {
                    if skip {
                        return Err(meta.error("`skip` given more than once"));
                    }
                    skip = true;
                    Ok(())
                } else {
                    Err(meta.error("expected `rename = \"...\"` or `skip`"))
                }
            })?;
        }
        if skip {
            continue;
        }
        let key = rename.map_or_else(
            || LitStr::new(&ident.unraw().to_string(), ident.span()),
            |lit| lit,
        );
        sets.push(quote! {
            __report.set(rt, #key, self.#ident)?;
        });
    }

    let (_, ty_generics, where_clause) = input.generics.split_for_impl();
    let generic_params = &input.generics.params;
    let impl_generics = if generic_params.is_empty() {
        quote!(<__Lang: ::vm::binding::Language>)
    } else {
        quote!(<__Lang: ::vm::binding::Language, #generic_params>)
    };

    Ok(quote! {
        #[automatically_derived]
        impl #impl_generics ::vm::binding::IntoReturn<__Lang> for #name #ty_generics #where_clause {
            fn into_return(
                self,
                rt: &mut ::vm::binding::Rt,
            ) -> ::vm::binding::PyResult<::vm::binding::Value> {
                let __report = ::vm::binding::Object::<__Lang>::new(rt)?;
                #(#sets)*
                ::core::result::Result::Ok(__report.value())
            }
        }
    })
}
