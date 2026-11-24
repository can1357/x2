//! Derives a native payload's trace from the contracts of its fields.

use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::spanned::Spanned;
use syn::{Data, DeriveInput, Error};

/// The `unsafe impl NativeObject` of a `#[native]` struct: `trace` visits every field
/// through `PayloadField`, so a field of an unsupported type fails to compile instead of
/// going untraced. Fields are reached by member access alone; no field type is named.
pub fn expand(input: &DeriveInput) -> syn::Result<TokenStream> {
    let name = &input.ident;
    let Data::Struct(data) = &input.data else {
        return Err(Error::new_spanned(
            name,
            "a native payload is a struct; implement `NativeObject` by hand for other types",
        ));
    };
    if !input.generics.params.is_empty() {
        return Err(Error::new_spanned(
            &input.generics,
            "a guest class wraps one concrete Rust type",
        ));
    }
    let visits = data
        .fields
        .iter()
        .zip(data.fields.members())
        .map(|(field, member)| {
            // The trait path carries the field type's span, so an unsupported field is
            // reported at its declaration.
            let visit = quote_spanned!(field.ty.span()=> ::vm::binding::PayloadField::trace_field);
            quote!(#visit(&self.#member, __tracer);)
        });
    Ok(quote! {
        // A user `Drop` impl could read a swept referent or run guest code during sweep.
        // With one, both impls below would apply to the payload and coherence rejects it.
        const _: () = {
            #[allow(dead_code, reason = "exists only for the coherence check below")]
            trait NativePayloadMustNotImplementDrop {}
            #[allow(drop_bounds, reason = "the bound detects a user destructor, not drop glue")]
            impl<T: ::core::ops::Drop> NativePayloadMustNotImplementDrop for T {}
            impl NativePayloadMustNotImplementDrop for #name {}
        };

        // SAFETY: every field is a `PayloadField`, whose contract covers tracing, barriers,
        // owned storage and destruction; each one is visited, and the guard above rules out
        // a destructor on the payload itself.
        #[automatically_derived]
        unsafe impl ::vm::binding::NativeObject for #name {
            #[inline]
            fn trace(&self, __tracer: &mut ::vm::binding::Tracer) {
                #(#visits)*
            }
        }
    })
}
