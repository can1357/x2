//! Lowers a declared pure Rust signature to the bytecode and machine calling conventions.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{Error, FnArg, Ident, ReturnType, Signature, Type};

use crate::Language;

struct Scalar {
    ty: Ident,
    kind: Ident,
}

impl Scalar {
    fn parse(ty: &Type) -> syn::Result<Self> {
        let error =
            || Error::new_spanned(ty, "`pure` requires f64, bool, i32 or u32 machine scalars");
        let Type::Path(path) = ty else {
            return Err(error());
        };
        let ident = path.path.get_ident().ok_or_else(error)?;
        let kind = match ident.to_string().as_str() {
            "f64" => "F64",
            "bool" => "Bool",
            "i32" => "I32",
            "u32" => "U32",
            _ => return Err(error()),
        };
        Ok(Self {
            ty: ident.clone(),
            kind: Ident::new(kind, ident.span()),
        })
    }
}

/// The unboxed entry of a `pure` function: its scalar parameters and result.
pub struct Machine {
    args: Vec<Scalar>,
    ret: Scalar,
}

impl Machine {
    pub fn parse(sig: &Signature) -> syn::Result<Self> {
        let ReturnType::Type(_, ret) = &sig.output else {
            return Err(Error::new_spanned(
                sig,
                "`pure` requires a scalar return type",
            ));
        };
        let args = sig
            .inputs
            .iter()
            .map(|arg| match arg {
                FnArg::Typed(arg) => Scalar::parse(&arg.ty),
                FnArg::Receiver(_) => Err(Error::new_spanned(arg, "expected a free function")),
            })
            .collect::<syn::Result<_>>()?;
        Ok(Self {
            args,
            ret: Scalar::parse(ret)?,
        })
    }

    /// The `extern "C"` entry and its `NativeSig`, shared by both languages.
    pub fn declare(&self, name: &Ident) -> TokenStream {
        let args: Vec<_> = (0..self.args.len())
            .map(|i| format_ident!("arg{i}"))
            .collect();
        let types = self.args.iter().map(|scalar| &scalar.ty);
        let kinds = self.args.iter().map(|scalar| &scalar.kind);
        let Scalar { ty: ret, kind } = &self.ret;
        quote! {
            extern "C" fn machine(#(#args: ::core::primitive::#types),*) -> ::core::primitive::#ret {
                super::#name(#(#args),*)
            }
            static SIG: ::vm::binding::NativeSig = ::vm::binding::NativeSig {
                entry: machine as *const (),
                thread: false,
                args: &[#(::vm::binding::SigArg::#kinds),*],
                ret: ::vm::binding::SigRet::#kind,
                effects: ::vm::binding::SigEffects::PURE,
            };
        }
    }

    /// Builder calls that give a definition the machine entry and `lang`'s register-window
    /// guard: the body runs on immediates only, anything else takes the boxed entry.
    pub fn attach(&self, lang: Language, args: &[Ident]) -> TokenStream {
        let marker = lang.marker();
        let python_ints = lang == Language::Python
            && self
                .args
                .iter()
                .any(|scalar| scalar.ty == "i32" || scalar.ty == "u32");
        let result = if self.ret.ty == "bool" {
            quote!(::core::option::Option::Some(
                ::vm::binding::Value::from_bool(result)
            ))
        } else if self.ret.ty == "f64" {
            quote!(::core::option::Option::Some(
                ::vm::binding::Value::from_f64(result)
            ))
        } else {
            quote!(::vm::binding::Value::int(::core::primitive::i64::from(
                result
            )))
        };
        quote! {
            .with_sig(&SIG).with_typed_window(&::vm::binding::TypedWindow {
                python_ints: #python_ints,
                call: |argv| {
                    let [#(#args),*] = argv else { return ::core::option::Option::None };
                    let result = machine(#(::vm::binding::Immediate::<#marker>::immediate(*#args)?),*);
                    #result
                },
            })
        }
    }
}
