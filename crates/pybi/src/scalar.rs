//! Lowers `pure`, `reads`, `leaf` and infallible scalar `#[native]` functions to x2's
//! typed calling conventions (`NativeSig` and `TypedWindow`, ADR 0184).

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{Error, FnArg, Ident, ReturnType, Signature, Type};

use crate::bind::{Context, ParamKind, Params};
use crate::options::Options;
use crate::Language;

/// One machine-level argument or return kind supported directly by `NativeSig`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScalarKind {
    F64,
    Bool,
    I32,
    U32,
    Value,
}

impl ScalarKind {
    fn parse_strict(ty: &Type) -> Option<Self> {
        let Type::Path(path) = ty else { return None };
        if path.qself.is_some() {
            return None;
        }
        let ident = path.path.segments.last()?;
        if !ident.arguments.is_empty() {
            return None;
        }
        match ident.ident.to_string().as_str() {
            "f64" => Some(Self::F64),
            "bool" => Some(Self::Bool),
            "i32" => Some(Self::I32),
            "u32" => Some(Self::U32),
            "Value" => Some(Self::Value),
            _ => None,
        }
    }

    fn parse_pure(ty: &Type) -> syn::Result<Self> {
        let error =
            || Error::new_spanned(ty, "`pure` requires f64, bool, i32 or u32 machine scalars");
        let kind = Self::parse_strict(ty).ok_or_else(error)?;
        if kind == Self::Value {
            return Err(error());
        }
        Ok(kind)
    }

    const fn is_int(self) -> bool {
        matches!(self, Self::I32 | Self::U32)
    }

    const fn is_immediate_scalar(self) -> bool {
        !matches!(self, Self::Value)
    }

    fn c_type(self) -> TokenStream {
        match self {
            Self::F64 => quote!(::core::primitive::f64),
            Self::Bool => quote!(::core::primitive::bool),
            Self::I32 => quote!(::core::primitive::i32),
            Self::U32 => quote!(::core::primitive::u32),
            Self::Value => quote!(::vm::binding::Value),
        }
    }

    fn sig_ident(self) -> Ident {
        let name = match self {
            Self::F64 => "F64",
            Self::Bool => "Bool",
            Self::I32 => "I32",
            Self::U32 => "U32",
            Self::Value => "Value",
        };
        Ident::new(name, proc_macro2::Span::call_site())
    }

    fn box_window_result(self) -> TokenStream {
        match self {
            Self::Bool => quote!(::core::option::Option::Some(
                ::vm::binding::Value::from_bool(result)
            )),
            Self::F64 => quote!(::core::option::Option::Some(
                ::vm::binding::Value::from_f64(result)
            )),
            Self::I32 | Self::U32 => quote!(::vm::binding::Value::int(
                ::core::primitive::i64::from(result)
            )),
            Self::Value => quote!(::core::option::Option::Some(result)),
        }
    }
}

/// How a free `#[native]` function exposes a typed machine entry beside its boxed entry.
pub enum TypedEntry {
    /// `#[native(pure)]`, `#[native(reads)]`, or an infallible non-`&mut Rt` scalar function:
    /// direct C return, no `IntoReturn` boxing.
    Direct {
        args: Vec<ScalarKind>,
        ret: ScalarKind,
        context: Context,
        effects: DirectEffects,
        lang_generic: bool,
        window: bool,
    },
    /// `#[native(leaf)]` / `#[native(leaf(...))]`: calls the Rust body directly from an
    /// `extern "C"` entry and boxes the return via `IntoReturn<L>`, reporting errors as
    /// `Value::ERR`.
    LeafBoxed {
        args: Vec<ScalarKind>,
        context: Context,
        effects: TokenStream,
        lang_generic: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DirectEffects {
    Pure,
    Reads,
    Writes,
}

impl DirectEffects {
    fn tokens(self) -> TokenStream {
        match self {
            Self::Pure => quote!(::vm::binding::SigEffects::PURE),
            Self::Reads => quote!(::vm::binding::SigEffects::READS),
            Self::Writes => quote!(::vm::binding::SigEffects::WRITES),
        }
    }
}

/// Maximum number of arguments lowered to a register-only `NativeSig` (leaves room for `th`).
const MAX_TYPED_ARGS: usize = 4;

impl TypedEntry {
    /// Plans a typed entry for `sig`, if its declaration and signature qualify.
    pub fn plan(
        sig: &Signature,
        params: &Params,
        options: &Options,
        exports: (bool, bool),
    ) -> syn::Result<Option<Self>> {
        if options.pure {
            if options.reads || options.leaf.is_some() || options.frames {
                return Err(Error::new_spanned(
                    sig,
                    "`pure` cannot be combined with `reads`, `leaf` or `frames`",
                ));
            }
            if params.lang_generic {
                return Err(Error::new_spanned(
                    sig,
                    "`pure` functions cannot be generic over `Language`",
                ));
            }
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
                    FnArg::Typed(arg) => ScalarKind::parse_pure(&arg.ty),
                    FnArg::Receiver(_) => Err(Error::new_spanned(arg, "expected a free function")),
                })
                .collect::<syn::Result<Vec<_>>>()?;
            let ret = ScalarKind::parse_pure(ret)?;
            return Ok(Some(Self::Direct {
                args,
                ret,
                context: Context::None,
                effects: DirectEffects::Pure,
                lang_generic: false,
                window: true,
            }));
        }

        if options.frames {
            if options.reads || options.leaf.is_some() {
                return Err(Error::new_spanned(
                    sig,
                    "`frames` cannot be combined with `reads` or `leaf`",
                ));
            }
            return Ok(None);
        }

        if options.reads && options.leaf.is_some() {
            return Err(Error::new_spanned(
                sig,
                "choose one of `reads` or `leaf`",
            ));
        }

        // Optional and variadic signatures keep the boxed call window.
        if params.variadic() || params.has_optional() || params.fixed().len() > MAX_TYPED_ARGS {
            if options.reads {
                return Err(Error::new_spanned(
                    sig,
                    "`reads` requires at most 4 required positional parameters and no variadic tail",
                ));
            }
            return Ok(None);
        }

        let mut args = Vec::with_capacity(params.fixed().len());
        let mut all_scalar_args = true;
        for param in params.fixed() {
            if param.kind != ParamKind::Value {
                all_scalar_args = false;
                break;
            }
            match ScalarKind::parse_strict(&param.ty) {
                Some(kind) => args.push(kind),
                None => {
                    all_scalar_args = false;
                    break;
                }
            }
        }

        if options.reads {
            if !all_scalar_args {
                return Err(Error::new_spanned(
                    sig,
                    "`reads` requires `Value`, `bool`, `f64`, `i32` or `u32` parameters",
                ));
            }
            let ret = match &sig.output {
                ReturnType::Type(_, ty) => ScalarKind::parse_strict(ty).ok_or_else(|| {
                    Error::new_spanned(
                        ty,
                        "`reads` requires a non-allocating `bool`, `f64`, `i32`, `u32` or `Value` return",
                    )
                })?,
                ReturnType::Default => {
                    return Err(Error::new_spanned(
                        sig,
                        "`reads` requires a return value",
                    ));
                }
            };
            let window = params.context == Context::None
                && !params.lang_generic
                && args.iter().all(|k| k.is_immediate_scalar())
                && ret.is_immediate_scalar();
            // Without a TypedWindow, compiled code has `python_ints = false`, so Python
            // integer arguments cannot be checked by SigArg alone.
            if exports.0 && !window && args.iter().any(|k| k.is_int()) {
                return Err(Error::new_spanned(
                    sig,
                    "`reads` with `&mut Rt`/`&mut VmThread` on Python cannot take `i32`/`u32` parameters yet",
                ));
            }
            return Ok(Some(Self::Direct {
                args,
                ret,
                context: params.context,
                effects: DirectEffects::Reads,
                lang_generic: params.lang_generic,
                window,
            }));
        }

        if let Some(leaf_effects) = &options.leaf {
            if !all_scalar_args {
                return Ok(None);
            }
            // Without a TypedWindow, Python integer arguments need the boxed entry's int check.
            if exports.0 && args.iter().any(|k| k.is_int()) {
                return Ok(None);
            }
            let effects = leaf_sig_effects(leaf_effects);
            return Ok(Some(Self::LeafBoxed {
                args,
                context: params.context,
                effects,
                lang_generic: params.lang_generic,
            }));
        }

        // Automatic typed entry for infallible, non-`&mut Rt`/`&mut VmThread` free functions over
        // direct machine scalars / `Value` (`SigEffects::WRITES`: never CSE'd or hoisted, no
        // alloc/raise/callback overhead).
        if params.context == Context::None && !params.lang_generic && all_scalar_args {
            let ReturnType::Type(_, ret_ty) = &sig.output else {
                return Ok(None);
            };
            let Some(ret) = ScalarKind::parse_strict(ret_ty) else {
                return Ok(None);
            };
            let window = args.iter().all(|k| k.is_immediate_scalar()) && ret.is_immediate_scalar();
            if exports.0 && !window && args.iter().any(|k| k.is_int()) {
                return Ok(None);
            }
            return Ok(Some(Self::Direct {
                args,
                ret,
                context: Context::None,
                effects: DirectEffects::Writes,
                lang_generic: false,
                window,
            }));
        }

        Ok(None)
    }

    /// Declares the `extern "C"` entry point(s) and static `NativeSig`(s) inside `mod #name`.
    pub fn declare(&self, name: &Ident, exports: (bool, bool)) -> TokenStream {
        match self {
            Self::Direct {
                args,
                ret,
                context,
                effects,
                lang_generic,
                ..
            } => {
                let effects = effects.tokens();
                if *lang_generic {
                    let py = exports.0.then(|| {
                        declare_direct(
                            name,
                            format_ident!("machine_py"),
                            format_ident!("SIG_PY"),
                            args,
                            *ret,
                            *context,
                            &effects,
                            Some(Language::Python),
                        )
                    });
                    let js = exports.1.then(|| {
                        declare_direct(
                            name,
                            format_ident!("machine_js"),
                            format_ident!("SIG_JS"),
                            args,
                            *ret,
                            *context,
                            &effects,
                            Some(Language::JavaScript),
                        )
                    });
                    quote!(#py #js)
                } else {
                    declare_direct(
                        name,
                        format_ident!("machine"),
                        format_ident!("SIG"),
                        args,
                        *ret,
                        *context,
                        &effects,
                        None,
                    )
                }
            }
            Self::LeafBoxed {
                args,
                context,
                effects,
                lang_generic,
            } => {
                let py = exports.0.then(|| {
                    declare_leaf_boxed(
                        name,
                        format_ident!("typed_py"),
                        format_ident!("SIG_PY"),
                        args,
                        *context,
                        effects,
                        Language::Python,
                        *lang_generic,
                    )
                });
                let js = exports.1.then(|| {
                    declare_leaf_boxed(
                        name,
                        format_ident!("typed_js"),
                        format_ident!("SIG_JS"),
                        args,
                        *context,
                        effects,
                        Language::JavaScript,
                        *lang_generic,
                    )
                });
                quote!(#py #js)
            }
        }
    }

    /// Builder calls attaching `.with_sig(...)` (and `.with_typed_window(...)` where applicable)
    /// to `lang`'s `MethodDef`.
    pub fn attach(&self, lang: Language, arg_idents: &[Ident]) -> TokenStream {
        match self {
            Self::Direct {
                args,
                ret,
                lang_generic,
                window,
                ..
            } => {
                let sig_ident = if *lang_generic {
                    match lang {
                        Language::Python => format_ident!("SIG_PY"),
                        Language::JavaScript => format_ident!("SIG_JS"),
                    }
                } else {
                    format_ident!("SIG")
                };
                if !*window {
                    return quote!(.with_sig(&#sig_ident));
                }
                let marker = lang.marker();
                let python_ints =
                    lang == Language::Python && args.iter().any(|scalar| scalar.is_int());
                let result = ret.box_window_result();
                quote! {
                    .with_sig(&#sig_ident).with_typed_window(&::vm::binding::TypedWindow {
                        python_ints: #python_ints,
                        call: |argv| {
                            let [#(#arg_idents),*] = argv else { return ::core::option::Option::None };
                            let result = machine(#(::vm::binding::Immediate::<#marker>::immediate(*#arg_idents)?),*);
                            #result
                        },
                    })
                }
            }
            Self::LeafBoxed { .. } => {
                let sig_ident = match lang {
                    Language::Python => format_ident!("SIG_PY"),
                    Language::JavaScript => format_ident!("SIG_JS"),
                };
                quote!(.with_sig(&#sig_ident))
            }
        }
    }
}

#[allow(clippy::too_many_arguments, reason = "generates one typed direct entry")]
fn declare_direct(
    name: &Ident,
    fn_ident: Ident,
    sig_ident: Ident,
    args: &[ScalarKind],
    ret: ScalarKind,
    context: Context,
    effects: &TokenStream,
    lang: Option<Language>,
) -> TokenStream {
    let arg_names: Vec<_> = (0..args.len()).map(|i| format_ident!("arg{i}")).collect();
    let arg_types: Vec<_> = args.iter().map(|s| s.c_type()).collect();
    let arg_kinds: Vec<_> = args.iter().map(|s| s.sig_ident()).collect();
    let ret_type = ret.c_type();
    let ret_kind = ret.sig_ident();
    let thread = context != Context::None;
    let th_param = thread.then(|| quote!(th: *mut ::vm::binding::Thread,));
    let turbofish = lang.map(|l| {
        let marker = l.marker();
        quote!(::<#marker>)
    });
    let body = match context {
        Context::None => quote!(super::#name #turbofish (#(#arg_names),*)),
        Context::Rt => quote! {{
            // SAFETY: compiled code calls typed entries with the running thread.
            let rt = unsafe { ::vm::binding::Rt::from_thread(th) };
            super::#name #turbofish (rt #(, #arg_names)*)
        }},
        Context::Vm => quote! {{
            // SAFETY: compiled code calls typed entries with the running thread.
            let rt = unsafe { ::vm::binding::Rt::from_thread(th) };
            // SAFETY: every native entry's `Rt` is embedded in its running `VmThread`.
            let vm = unsafe { ::vm::binding::VmThread::from_rt(rt) };
            super::#name #turbofish (vm #(, #arg_names)*)
        }},
    };
    quote! {
        extern "C" fn #fn_ident(#th_param #(#arg_names: #arg_types),*) -> #ret_type {
            #body
        }
        static #sig_ident: ::vm::binding::NativeSig = ::vm::binding::NativeSig {
            entry: #fn_ident as *const (),
            thread: #thread,
            args: &[#(::vm::binding::SigArg::#arg_kinds),*],
            ret: ::vm::binding::SigRet::#ret_kind,
            effects: #effects,
        };
    }
}

#[allow(clippy::too_many_arguments, reason = "generates one typed leaf entry")]
fn declare_leaf_boxed(
    name: &Ident,
    fn_ident: Ident,
    sig_ident: Ident,
    args: &[ScalarKind],
    context: Context,
    effects: &TokenStream,
    lang: Language,
    lang_generic: bool,
) -> TokenStream {
    let marker = lang.marker();
    let arg_names: Vec<_> = (0..args.len()).map(|i| format_ident!("arg{i}")).collect();
    let arg_types: Vec<_> = args.iter().map(|s| s.c_type()).collect();
    let arg_kinds: Vec<_> = args.iter().map(|s| s.sig_ident()).collect();
    let turbofish = lang_generic.then(|| quote!(::<#marker>));
    let call = match context {
        Context::None => quote!(super::#name #turbofish (#(#arg_names),*)),
        Context::Rt => quote!(super::#name #turbofish (rt #(, #arg_names)*)),
        Context::Vm => quote! {{
            // SAFETY: every native entry's `Rt` is embedded in its running `VmThread`.
            let vm = unsafe { ::vm::binding::VmThread::from_rt(rt) };
            super::#name #turbofish (vm #(, #arg_names)*)
        }},
    };
    quote! {
        extern "C" fn #fn_ident(th: *mut ::vm::binding::Thread #(, #arg_names: #arg_types)*) -> ::vm::binding::Value {
            // SAFETY: compiled code calls typed entries with the running thread.
            let rt = unsafe { ::vm::binding::Rt::from_thread(th) };
            let result = #call;
            ::vm::binding::IntoReturn::<#marker>::into_return(result, rt)
                .unwrap_or(::vm::binding::Value::ERR)
        }
        static #sig_ident: ::vm::binding::NativeSig = ::vm::binding::NativeSig {
            entry: #fn_ident as *const (),
            thread: true,
            args: &[#(::vm::binding::SigArg::#arg_kinds),*],
            ret: ::vm::binding::SigRet::Value,
            effects: #effects,
        };
    }
}

fn leaf_sig_effects(declared: &[Ident]) -> TokenStream {
    if declared.is_empty() {
        return quote! {
            ::vm::binding::SigEffects::WRITES
                .union(::vm::binding::SigEffects::ALLOCATES)
                .union(::vm::binding::SigEffects::THROWS)
        };
    }
    let extra = declared.iter().map(|effect| match effect.to_string().as_str() {
        "reads" => quote!(.union(::vm::binding::SigEffects::READS)),
        "writes" => quote!(.union(::vm::binding::SigEffects::WRITES)),
        _ => quote!(),
    });
    quote! {
        ::vm::binding::SigEffects::ALLOCATES
            .union(::vm::binding::SigEffects::THROWS)
            #(#extra)*
    }
}
