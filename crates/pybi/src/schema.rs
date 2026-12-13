//! Emits static `vm::binding::schema` metadata from parsed Rust signatures.

use proc_macro2::TokenStream;
use quote::quote;
use syn::{GenericArgument, PathArguments, ReturnType, Type};

/// Maps a Rust type (including wrappers like `PyResult<T>`, `Result<T, Fault>`, `Option<T>`,
/// `Vec<T>`, `Gc<T>`, tuples and `&T`) to a `::vm::binding::TypeRef` expression.
pub fn type_ref(ty: &Type, self_name: Option<&str>) -> TokenStream {
    match ty {
        Type::Tuple(tuple) if tuple.elems.is_empty() => quote!(::vm::binding::TypeRef::Void),
        Type::Tuple(tuple) => {
            let elems = tuple.elems.iter().map(|elem| type_ref(elem, self_name));
            quote!(::vm::binding::TypeRef::Tuple(&[#(#elems),*]))
        }
        Type::Reference(reference) => type_ref(&reference.elem, self_name),
        Type::Group(group) => type_ref(&group.elem, self_name),
        Type::Paren(paren) => type_ref(&paren.elem, self_name),
        Type::Path(path) if path.qself.is_none() => {
            let Some(last) = path.path.segments.last() else {
                return quote!(::vm::binding::TypeRef::Any);
            };
            let ident = last.ident.to_string();
            let first_type_arg = || match &last.arguments {
                PathArguments::AngleBracketed(args) => args.args.iter().find_map(|arg| match arg {
                    GenericArgument::Type(inner) => Some(inner),
                    _ => None,
                }),
                _ => None,
            };
            match ident.as_str() {
                "PyResult" | "Result" => match first_type_arg() {
                    Some(inner) => type_ref(inner, self_name),
                    None => quote!(::vm::binding::TypeRef::Any),
                },
                "Option" => match first_type_arg() {
                    Some(inner) => {
                        let inner = type_ref(inner, self_name);
                        quote!(::vm::binding::TypeRef::Optional(&#inner))
                    }
                    None => quote!(::vm::binding::TypeRef::Any),
                },
                "Nullable" => match first_type_arg() {
                    Some(inner) => {
                        let inner = type_ref(inner, self_name);
                        quote!(::vm::binding::TypeRef::Nullable(&#inner))
                    }
                    None => quote!(::vm::binding::TypeRef::Any),
                },
                "Vec" => match first_type_arg() {
                    Some(inner) => {
                        let inner = type_ref(inner, self_name);
                        quote!(::vm::binding::TypeRef::Array(&#inner))
                    }
                    None => quote!(::vm::binding::TypeRef::List),
                },
                "Box" => match first_type_arg() {
                    Some(Type::Slice(slice)) if is_ident(&slice.elem, "u8") => {
                        quote!(::vm::binding::TypeRef::Bytes)
                    }
                    Some(inner) => type_ref(inner, self_name),
                    None => quote!(::vm::binding::TypeRef::Any),
                },
                "Gc" => match first_type_arg() {
                    Some(inner) if is_ident(inner, "Str") => quote!(::vm::binding::TypeRef::Str),
                    Some(inner) if is_ident(inner, "Bytes") => quote!(::vm::binding::TypeRef::Bytes),
                    Some(inner) if is_ident(inner, "Code") => quote!(::vm::binding::TypeRef::Code),
                    Some(inner) if is_ident(inner, "Function") => quote!(::vm::binding::TypeRef::Function),
                    Some(inner) if is_ident(inner, "Dict") => quote!(::vm::binding::TypeRef::Dict),
                    Some(inner) if is_ident(inner, "List") => quote!(::vm::binding::TypeRef::List),
                    Some(inner) => type_ref(inner, self_name),
                    None => quote!(::vm::binding::TypeRef::Any),
                },
                "bool" => quote!(::vm::binding::TypeRef::Bool),
                "i8" | "i16" | "i32" | "i64" | "isize" | "u8" | "u16" | "u32" | "u64" | "usize" => {
                    quote!(::vm::binding::TypeRef::Int)
                }
                "f32" | "f64" => quote!(::vm::binding::TypeRef::Float),
                "str" | "String" => quote!(::vm::binding::TypeRef::Str),
                "Bytes" => quote!(::vm::binding::TypeRef::Bytes),
                "Object" => quote!(::vm::binding::TypeRef::Dict),
                "Array" => quote!(::vm::binding::TypeRef::List),
                "Value" | "This" => quote!(::vm::binding::TypeRef::Any),
                "Self" => {
                    let name = self_name.unwrap_or("Self");
                    quote!(::vm::binding::TypeRef::Named(#name))
                }
                other => quote!(::vm::binding::TypeRef::Named(#other)),
            }
        }
        _ => quote!(::vm::binding::TypeRef::Any),
    }
}

/// Maps a function's [`ReturnType`] to a `::vm::binding::TypeRef` expression.
pub fn return_type_ref(output: &ReturnType, self_name: Option<&str>) -> TokenStream {
    match output {
        ReturnType::Default => quote!(::vm::binding::TypeRef::Void),
        ReturnType::Type(_, ty) => type_ref(ty, self_name),
    }
}

fn is_ident(ty: &Type, expected: &str) -> bool {
    matches!(ty, Type::Path(path) if path.qself.is_none()
        && path.path.segments.last().is_some_and(|s| s.ident == expected && s.arguments.is_empty()))
}
