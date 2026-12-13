//! Binds a Rust signature to a native call window: argument reads, conversions, the call.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::ext::IdentExt;
use syn::{
    Error, FnArg, GenericArgument, GenericParam, Ident, LitStr, Pat, PathArguments, ReturnType,
    Signature, Type, TypeParamBound,
};

use crate::{Language, Policy};

/// How a fixed positional parameter reaches the Rust function.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ParamKind {
    /// A required owned Rust value, converted or validated from the guest value.
    Value,
    /// Trailing `Option<T>`: missing or `None` (Python) / `undefined` (JS) becomes `None`.
    Optional,
    /// Trailing `Nullable<T>`: missing, `None` (Python), or `undefined`/`null` (JS) becomes `Nullable(None)`.
    Nullable,
    /// `&T`: another native object's payload, borrowed in place.
    Payload,
}

/// One fixed positional parameter parsed from a Rust signature.
pub struct FixedParam {
    pub kind: ParamKind,
    pub name: String,
    /// The parameter's Rust type (unwrapped `T` for `Option<T>` / `Nullable<T>`).
    pub ty: Type,
}

/// Which runtime context a native function takes first (after `&self`/`this`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Context {
    None,
    Rt,
    Vm,
}

/// A parsed parameter list.
pub struct Params {
    fixed: Vec<FixedParam>,
    /// Starts with `&self`.
    pub receiver: bool,
    /// Takes `this: This` (after `&self`, before `&mut Rt`/`&mut VmThread`): the receiver as a value.
    pub this: bool,
    /// Leading `&mut Rt` or `&mut VmThread`, if any.
    pub context: Context,
    /// Generic over `<L: Language>`.
    pub lang_generic: bool,
    /// Ends with `&[Value]`: the name of that parameter.
    rest: Option<String>,
}

/// What a generated entry calls.
#[derive(Clone, Copy)]
pub enum Target<'a> {
    /// A free function, called from the definitions module beside it.
    Function(&'a Ident),
    /// `<ty>::name`, given the receiver's payload first when the parameters start with
    /// `&self`.
    Associated { ty: &'a Type, name: &'a Ident },
}

/// Where an entry finds its receiver.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Receiver {
    /// The call window's `self`: a sealed class's instance, a static's class or module.
    Window,
    /// The first argument, as a `js_receiver` native gets `this`.
    FirstArgument,
    /// The first argument of an open class's `__init__`, whose result replaces an ES5
    /// call's result unless it is `undefined`.
    Initializer,
}

/// How a fallible `Self` / `&Self` return reports errors.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Fallible {
    No,
    PyResult,
    Fault,
}

/// What becomes of the Rust return value.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Returns {
    /// Converted with `IntoReturn`.
    Value,
    /// `&Self`: the receiver itself, as chaining methods return it.
    Receiver { fallible: Fallible },
    /// `Self`: a new instance of the class.
    Instance { fallible: Fallible },
    /// A constructor's `Self` in the `__new__` of a sealed class, whose receiver is the
    /// class being constructed.
    Construct { fallible: Fallible },
    /// A constructor's `Self` in the `__init__` of a subclassable class, whose receiver is
    /// the instance being initialized.
    Initialize { fallible: Fallible },
}

fn named(ty: &Type, name: &str) -> bool {
    matches!(ty, Type::Path(path) if path.qself.is_none()
        && path.path.segments.last().is_some_and(|s| s.ident == name && s.arguments.is_empty()))
}

fn single_type_arg<'a>(ty: &'a Type, wrapper: &str) -> Option<&'a Type> {
    let Type::Path(path) = ty else { return None };
    if path.qself.is_some() {
        return None;
    }
    let last = path
        .path
        .segments
        .last()
        .filter(|last| last.ident == wrapper)?;
    let PathArguments::AngleBracketed(arguments) = &last.arguments else {
        return None;
    };
    match arguments.args.first() {
        Some(GenericArgument::Type(inner)) if arguments.args.len() == 1 => Some(inner),
        _ => None,
    }
}

/// `T` of a `PyResult<T>` or `Result<T, Fault>`.
fn fallible(ty: &Type) -> Option<(&Type, Fallible)> {
    if let Some(inner) = single_type_arg(ty, "PyResult") {
        return Some((inner, Fallible::PyResult));
    }
    let Type::Path(path) = ty else { return None };
    if path.qself.is_some() {
        return None;
    }
    let last = path
        .path
        .segments
        .last()
        .filter(|last| last.ident == "Result")?;
    let PathArguments::AngleBracketed(arguments) = &last.arguments else {
        return None;
    };
    if arguments.args.len() != 2 {
        return None;
    }
    let mut iter = arguments.args.iter();
    let Some(GenericArgument::Type(ok)) = iter.next() else {
        return None;
    };
    let Some(GenericArgument::Type(err)) = iter.next() else {
        return None;
    };
    named(err, "Fault").then_some((ok, Fallible::Fault))
}

fn propagate(fallible: Fallible, marker: &TokenStream) -> TokenStream {
    match fallible {
        Fallible::No => quote!(),
        Fallible::PyResult => quote!(?),
        Fallible::Fault => {
            quote!(.map_err(|__fault| <#marker as ::vm::binding::Language>::raise(rt, __fault))?)
        }
    }
}

impl Returns {
    /// Classifies `output` for a function of `this`'s impl block (`None`: a free function,
    /// whose result is always converted).
    pub fn parse(output: &ReturnType, this: Option<&Type>) -> Self {
        let (ReturnType::Type(_, ty), Some(this)) = (output, this) else {
            return Self::Value;
        };
        let (inner, fallible) = fallible(ty).unwrap_or((&**ty, Fallible::No));
        let own =
            |ty: &Type| named(ty, "Self") || quote!(#ty).to_string() == quote!(#this).to_string();
        match inner {
            Type::Reference(reference)
                if reference.mutability.is_none() && own(&reference.elem) =>
            {
                Self::Receiver { fallible }
            }
            ty if own(ty) => Self::Instance { fallible },
            _ => Self::Value,
        }
    }
}

impl Params {
    /// Parses `sig`. `method` permits a leading `&self`.
    pub fn parse(sig: &Signature, method: bool) -> syn::Result<Self> {
        if sig.asyncness.is_some()
            || sig.unsafety.is_some()
            || sig.abi.is_some()
            || sig.variadic.is_some()
        {
            return Err(Error::new_spanned(
                sig,
                "a native entry requires a safe, synchronous Rust function",
            ));
        }
        let lang_generic = if sig.generics.params.is_empty() && sig.generics.where_clause.is_none() {
            false
        } else if sig.generics.params.len() == 1 && sig.generics.where_clause.is_none() {
            let valid = matches!(
                sig.generics.params.first(),
                Some(GenericParam::Type(tp))
                    if tp.bounds.iter().any(|bound| matches!(
                        bound,
                        TypeParamBound::Trait(tb)
                            if tb.path.segments.last().is_some_and(|s| s.ident == "Language")
                    ))
            );
            if !valid {
                return Err(Error::new_spanned(
                    &sig.generics,
                    "a generic native accepts only a single `<L: Language>` type parameter",
                ));
            }
            true
        } else {
            return Err(Error::new_spanned(
                &sig.generics,
                "a generic native accepts only a single `<L: Language>` type parameter",
            ));
        };
        let mut params = Self {
            fixed: Vec::new(),
            receiver: false,
            this: false,
            context: Context::None,
            lang_generic,
            rest: None,
        };
        let mut inputs = sig.inputs.iter().peekable();
        if let Some(FnArg::Receiver(receiver)) = inputs.peek() {
            if !method {
                return Err(Error::new_spanned(
                    receiver,
                    "`self` needs a `#[native] impl` block",
                ));
            }
            if receiver.reference.is_none()
                || receiver.mutability.is_some()
                || receiver.colon_token.is_some()
            {
                return Err(Error::new_spanned(
                    receiver,
                    "a native method takes `&self`: guest code can re-enter it, so state changes go through a `Cell` or a guest collection",
                ));
            }
            params.receiver = true;
            inputs.next();
        }
        if let Some(FnArg::Typed(arg)) = inputs.peek()
            && named(&arg.ty, "This")
        {
            if !method {
                return Err(Error::new_spanned(
                    arg,
                    "`this: This` needs a `#[native] impl` block",
                ));
            }
            params.this = true;
            inputs.next();
        }
        let count = inputs.len();
        let mut seen_optional = false;
        for (index, input) in inputs.enumerate() {
            let FnArg::Typed(arg) = input else {
                return Err(Error::new_spanned(input, "`self` must come first"));
            };
            if named(&arg.ty, "This") {
                return Err(Error::new_spanned(
                    arg,
                    "`this: This` comes first, after any `&self`",
                ));
            }
            if let Some(attr) = arg.attrs.first() {
                return Err(Error::new_spanned(
                    attr,
                    "attributes on native parameters are not supported",
                ));
            }
            let name = match &*arg.pat {
                Pat::Ident(pat) => pat.ident.unraw().to_string(),
                _ => format!("arg{index}"),
            };
            let (kind, ty) = match &*arg.ty {
                Type::Reference(reference) if reference.mutability.is_some() => {
                    if index != 0 {
                        return Err(Error::new_spanned(
                            reference,
                            "the only `&mut` parameter is a leading `&mut Rt` or `&mut VmThread`",
                        ));
                    }
                    if named(&reference.elem, "Rt") {
                        params.context = Context::Rt;
                        continue;
                    }
                    if named(&reference.elem, "VmThread") {
                        params.context = Context::Vm;
                        continue;
                    }
                    return Err(Error::new_spanned(
                        reference,
                        "the only `&mut` parameter is a leading `&mut Rt` or `&mut VmThread`",
                    ));
                }
                Type::Reference(reference) => match &*reference.elem {
                    Type::Slice(slice) if index + 1 == count && named(&slice.elem, "Value") => {
                        params.rest = Some(name);
                        continue;
                    }
                    Type::Slice(_) => {
                        return Err(Error::new_spanned(
                            reference,
                            "the only slice parameter is a trailing `&[Value]`",
                        ));
                    }
                    elem if named(elem, "str") => {
                        return Err(Error::new_spanned(
                            reference,
                            "take `Gc<Str>`: the VM string is used in place, without a UTF-8 copy",
                        ));
                    }
                    elem => (ParamKind::Payload, elem.clone()),
                },
                ty => {
                    if let Some(inner) = single_type_arg(ty, "Option") {
                        (ParamKind::Optional, inner.clone())
                    } else if let Some(inner) = single_type_arg(ty, "Nullable") {
                        (ParamKind::Nullable, inner.clone())
                    } else {
                        (ParamKind::Value, ty.clone())
                    }
                }
            };
            let is_optional = matches!(kind, ParamKind::Optional | ParamKind::Nullable);
            if is_optional {
                seen_optional = true;
            } else if seen_optional {
                return Err(Error::new_spanned(
                    arg,
                    "a required parameter cannot follow an `Option` or `Nullable` parameter",
                ));
            }
            params.fixed.push(FixedParam { kind, name, ty });
        }
        if params.fixed.len() >= usize::from(u16::MAX) {
            return Err(Error::new_spanned(
                &sig.inputs,
                "too many native parameters",
            ));
        }
        Ok(params)
    }

    /// The fixed positional parameters in declaration order.
    pub fn fixed(&self) -> &[FixedParam] {
        &self.fixed
    }

    /// The number of fixed positional parameters (required + optional).
    pub const fn count(&self) -> u16 {
        self.fixed.len() as u16
    }

    /// The number of required fixed positional parameters.
    pub fn required(&self) -> u16 {
        self.fixed
            .iter()
            .take_while(|p| !matches!(p.kind, ParamKind::Optional | ParamKind::Nullable))
            .count() as u16
    }

    /// Whether any fixed parameter is `Option<T>` or `Nullable<T>`.
    pub fn has_optional(&self) -> bool {
        self.required() < self.count()
    }

    /// Whether a variadic `&[Value]` tail follows the fixed parameters.
    pub const fn variadic(&self) -> bool {
        self.rest.is_some()
    }

    /// The local of each fixed parameter in a generated entry.
    pub fn args(&self) -> Vec<Ident> {
        (0..self.fixed.len())
            .map(|index| format_ident!("arg{index}"))
            .collect()
    }

    /// Emits `ParamSchema` entries for declaration generation.
    pub fn param_schemas(&self, self_name: Option<&str>) -> Vec<TokenStream> {
        let mut out: Vec<TokenStream> = self
            .fixed
            .iter()
            .map(|param| {
                let name = &param.name;
                let ty = crate::schema::type_ref(&param.ty, self_name);
                let optional = matches!(param.kind, ParamKind::Optional | ParamKind::Nullable);
                let nullable = param.kind == ParamKind::Nullable;
                quote! {
                    ::vm::binding::ParamSchema {
                        name: #name,
                        ty: #ty,
                        optional: #optional,
                        nullable: #nullable,
                        variadic: false,
                    }
                }
            })
            .collect();
        if let Some(rest) = &self.rest {
            out.push(quote! {
                ::vm::binding::ParamSchema {
                    name: #rest,
                    ty: ::vm::binding::TypeRef::Any,
                    optional: false,
                    nullable: false,
                    variadic: true,
                }
            });
        }
        out
    }

    /// CPython's text signature of these parameters after `first` (`$module`, `$self`,
    /// `$type`): everything is positional-only.
    pub fn signature(&self, first: Option<&str>) -> String {
        let mut parts: Vec<String> = first.map(str::to_owned).into_iter().collect();
        parts.extend(self.fixed.iter().map(|param| {
            if matches!(param.kind, ParamKind::Optional | ParamKind::Nullable) {
                format!("{}=None", param.name)
            } else {
                param.name.clone()
            }
        }));
        if !parts.is_empty() {
            parts.push("/".to_owned());
        }
        parts.extend(self.rest.iter().map(|rest| format!("*{rest}")));
        format!("({})", parts.join(", "))
    }

    /// Statements binding `arg` from a single guest value expression `read`.
    fn bind_value(
        kind: ParamKind,
        lang: Language,
        policy: Policy,
        arg: &Ident,
        read: &TokenStream,
    ) -> TokenStream {
        let marker = lang.marker();
        let convert = match policy {
            Policy::Coerce => quote!(::vm::binding::FromArg::<#marker>::from_arg),
            Policy::Validate => quote!(::vm::binding::ValidateArg::<#marker>::validate_arg),
        };
        match kind {
            ParamKind::Value => quote!(let #arg = #convert(rt, #read)?;),
            ParamKind::Optional => {
                let absent = match lang {
                    Language::Python => quote!(__v.is_none()),
                    Language::JavaScript => quote!(__v.is_undefined()),
                };
                quote! {
                    let #arg = {
                        let __v: ::vm::binding::Value = #read;
                        if #absent {
                            ::core::option::Option::None
                        } else {
                            ::core::option::Option::Some(#convert(rt, __v)?)
                        }
                    };
                }
            }
            ParamKind::Nullable => {
                let absent = match lang {
                    Language::Python => quote!(__v.is_none()),
                    Language::JavaScript => quote!(__v.is_none() || __v.is_undefined()),
                };
                quote! {
                    let #arg = ::vm::binding::Nullable({
                        let __v: ::vm::binding::Value = #read;
                        if #absent {
                            ::core::option::Option::None
                        } else {
                            ::core::option::Option::Some(#convert(rt, __v)?)
                        }
                    });
                }
            }
            ParamKind::Payload => {
                let slot = format_ident!("{}_slot", arg);
                quote! {
                    let #slot: ::vm::binding::Value = #read;
                    let #arg = ::vm::binding::class_arg::<#marker, _>(rt, &#slot)?;
                }
            }
        }
    }

    /// Statements binding `arg` from `argv` at `index` when `kind` may be optional/nullable.
    fn bind_indexed(
        kind: ParamKind,
        lang: Language,
        policy: Policy,
        arg: &Ident,
        index: usize,
        direct: bool,
    ) -> TokenStream {
        if direct {
            return Self::bind_value(kind, lang, policy, arg, &quote!(#arg));
        }
        let marker = lang.marker();
        let convert = match policy {
            Policy::Coerce => quote!(::vm::binding::FromArg::<#marker>::from_arg),
            Policy::Validate => quote!(::vm::binding::ValidateArg::<#marker>::validate_arg),
        };
        match kind {
            ParamKind::Optional => {
                let present = match lang {
                    Language::Python => quote!(|__v| !__v.is_none()),
                    Language::JavaScript => quote!(|__v| !__v.is_undefined()),
                };
                quote! {
                    let #arg = match argv.get(#index).copied().filter(#present) {
                        ::core::option::Option::Some(__v) => ::core::option::Option::Some(#convert(rt, __v)?),
                        ::core::option::Option::None => ::core::option::Option::None,
                    };
                }
            }
            ParamKind::Nullable => {
                let present = match lang {
                    Language::Python => quote!(|__v| !__v.is_none()),
                    Language::JavaScript => quote!(|__v| !__v.is_none() && !__v.is_undefined()),
                };
                quote! {
                    let #arg = ::vm::binding::Nullable(
                        match argv.get(#index).copied().filter(#present) {
                            ::core::option::Option::Some(__v) => ::core::option::Option::Some(#convert(rt, __v)?),
                            ::core::option::Option::None => ::core::option::Option::None,
                        }
                    );
                }
            }
            ParamKind::Value | ParamKind::Payload => {
                let read = match lang {
                    Language::Python => quote!(argv[#index]),
                    Language::JavaScript => {
                        quote!(argv.get(#index).copied().unwrap_or(::vm::binding::Value::UNDEFINED))
                    }
                };
                Self::bind_value(kind, lang, policy, arg, &read)
            }
        }
    }

    /// The `NativeFn` that reads these parameters from `lang`'s call window, calls
    /// `target` and encodes `returns`; the receiver is the window's `self`.
    pub fn entry(
        &self,
        lang: Language,
        target: Target<'_>,
        policy: Policy,
        returns: Returns,
    ) -> TokenStream {
        self.entry_from(lang, target, policy, returns, Receiver::Window)
    }

    /// As [`Self::entry`] for a JavaScript entry whose receiver comes as `source` says: the
    /// methods of an open class are `js_receiver` natives, called with `this` first.
    pub fn entry_from(
        &self,
        lang: Language,
        target: Target<'_>,
        policy: Policy,
        returns: Returns,
        source: Receiver,
    ) -> TokenStream {
        let marker = lang.marker();
        let count = self.count();
        let required = self.required();
        let args = self.args();
        let direct = match (lang, count, self.has_optional(), self.variadic(), source) {
            (_, _, _, _, Receiver::FirstArgument | Receiver::Initializer) => None,
            (_, _, true, _, _) => None,
            (Language::Python, 0, false, false, _) => Some(quote!(NoArgs)),
            (Language::Python, 1, false, false, _) => Some(quote!(OneArg)),
            (Language::JavaScript, 0, false, false, _) => Some(quote!(JsNoArgs)),
            (Language::JavaScript, 1, false, false, _) => Some(quote!(JsOneArg)),
            (Language::JavaScript, 2, false, false, _) => Some(quote!(JsTwoArgs)),
            _ => None,
        };
        let binds = self
            .fixed
            .iter()
            .zip(&args)
            .enumerate()
            .map(|(index, (param, arg))| {
                Self::bind_indexed(param.kind, lang, policy, arg, index, direct.is_some())
            });
        let receiver = self.this.then(|| quote!(::vm::binding::This::new(this),));
        let context_arg = match self.context {
            Context::None => quote!(),
            Context::Rt => quote!(rt,),
            Context::Vm => quote!(__vm,),
        };
        let rest = self.variadic().then(|| {
            let start = usize::from(count);
            match lang {
                _ if start == 0 => quote!(argv),
                Language::Python => quote!(&argv[#start..]),
                Language::JavaScript => quote!(argv.get(#start..).unwrap_or_default()),
            }
        });
        let actual = quote!(#receiver #context_arg #(#args,)* #rest);
        let turbofish = self.lang_generic.then(|| quote!(::<#marker>));
        let (payload, raw_call) = match target {
            Target::Function(name) => (None, quote!(super::#name #turbofish (#actual))),
            Target::Associated { ty, name } if self.receiver => (
                Some(quote!(let payload = ::vm::binding::class_ref::<#ty>(rt, &this)?;)),
                quote!(<#ty>::#name #turbofish (payload, #actual)),
            ),
            Target::Associated { ty, name } => (None, quote!(<#ty>::#name #turbofish (#actual))),
        };
        let invoke = match self.context {
            Context::Vm => quote! {{
                // SAFETY: every native entry receives the `Rt` embedded in its running `VmThread`.
                let __vm = unsafe { ::vm::binding::VmThread::from_rt(rt) };
                #raw_call
            }},
            Context::None | Context::Rt => raw_call,
        };
        let (finish, class) = match (returns, target) {
            (Returns::Receiver { fallible }, Target::Associated { ty, .. }) => {
                let prop = propagate(fallible, &marker);
                (
                    quote!({ let _: &#ty = result #prop; ::core::result::Result::Ok(this) }),
                    true,
                )
            }
            // `CLASS` is the static of the class this entry is in.
            (Returns::Instance { fallible }, Target::Associated { ty, .. }) => {
                let prop = propagate(fallible, &marker);
                (
                    quote!({
                        let __value = result #prop;
                        ::vm::binding::class_instance::<#ty>(rt, &CLASS, __value)
                    }),
                    false,
                )
            }
            (Returns::Construct { fallible }, Target::Associated { ty, .. }) => {
                let prop = propagate(fallible, &marker);
                (
                    quote!({
                        let __value = result #prop;
                        ::vm::binding::class_alloc::<#ty>(rt, this, __value)
                    }),
                    true,
                )
            }
            (Returns::Initialize { fallible }, Target::Associated { ty, .. }) => {
                let prop = propagate(fallible, &marker);
                (
                    quote!({
                        let __value = result #prop;
                        ::vm::binding::class_init::<#ty>(rt, this, __value)
                    }),
                    true,
                )
            }
            _ if source == Receiver::Initializer => (
                quote!(::vm::binding::init_return(::vm::binding::IntoReturn::<#marker>::into_return(result, rt))),
                false,
            ),
            _ => (
                quote!(::vm::binding::IntoReturn::<#marker>::into_return(result, rt)),
                false,
            ),
        };
        let shift = (source != Receiver::Window).then(|| {
            let this = self.this.then(|| {
                quote!(let this = argv.first().copied().unwrap_or(::vm::binding::Value::UNDEFINED);)
            });
            let rest = (count > 0 || self.variadic())
                .then(|| quote!(let argv = argv.get(1..).unwrap_or_default();));
            quote!(#this #rest)
        });
        let this = if source == Receiver::Window && (self.receiver || self.this || class) {
            quote!(this)
        } else {
            quote!(_)
        };
        let body = quote! {{
            #shift
            #payload
            #(#binds)*
            let result = #invoke;
            #finish
        }};
        if let Some(variant) = direct {
            quote!(::vm::binding::NativeFn::#variant(|rt, #this, #(#args),*| #body))
        } else {
            let (min, max) = match lang {
                Language::Python if self.variadic() => {
                    (required, quote!(::vm::binding::NativeFn::VARARGS))
                }
                Language::Python => (required, quote!(#count)),
                Language::JavaScript => (0, quote!(::vm::binding::NativeFn::VARARGS)),
            };
            let argv = if (shift.is_some() && self.this) || count > 0 || self.variadic() {
                quote!(argv)
            } else {
                quote!(_)
            };
            quote!(::vm::binding::NativeFn::Positional { min: #min, max: #max, f: |rt, #this, #argv| #body })
        }
    }

    /// A `GetterFn` reading a property through `<ty>::name(&self)`, with an empty rest slice
    /// when the body takes one.
    pub fn getter(&self, lang: Language, ty: &Type, name: &Ident) -> TokenStream {
        let marker = lang.marker();
        let turbofish = self.lang_generic.then(|| quote!(::<#marker>));
        let context_arg = match self.context {
            Context::None => quote!(),
            Context::Rt => quote!(, rt),
            Context::Vm => quote!(, __vm),
        };
        let rest = self.variadic().then(|| quote!(, &[]));
        let raw_call = quote!(<#ty>::#name #turbofish (payload #context_arg #rest));
        let invoke = match self.context {
            Context::Vm => quote! {{
                // SAFETY: every native entry receives the `Rt` embedded in its running `VmThread`.
                let __vm = unsafe { ::vm::binding::VmThread::from_rt(rt) };
                #raw_call
            }},
            Context::None | Context::Rt => raw_call,
        };
        quote! {
            |rt, this| {
                let payload = ::vm::binding::class_ref::<#ty>(rt, &this)?;
                let result = #invoke;
                ::vm::binding::IntoReturn::<#marker>::into_return(result, rt)
            }
        }
    }

    /// A `SetterFn` writing `property` through `<ty>::name(&self, value)`. Deleting raises.
    pub fn setter(
        &self,
        lang: Language,
        ty: &Type,
        name: &Ident,
        policy: Policy,
        property: &LitStr,
    ) -> TokenStream {
        let marker = lang.marker();
        let turbofish = self.lang_generic.then(|| quote!(::<#marker>));
        let receiver = self.this.then(|| quote!(::vm::binding::This::new(this),));
        let context_arg = match self.context {
            Context::None => quote!(),
            Context::Rt => quote!(rt,),
            Context::Vm => quote!(__vm,),
        };
        let value = format_ident!("value");
        let bind = Self::bind_value(self.fixed[0].kind, lang, policy, &value, &quote!(value));
        let raw_call = quote!(<#ty>::#name #turbofish (payload, #receiver #context_arg value));
        let invoke = match self.context {
            Context::Vm => quote! {{
                // SAFETY: every native entry receives the `Rt` embedded in its running `VmThread`.
                let __vm = unsafe { ::vm::binding::VmThread::from_rt(rt) };
                #raw_call
            }},
            Context::None | Context::Rt => raw_call,
        };
        quote! {
            |rt, this, value| {
                let ::core::option::Option::Some(value) = value else {
                    return ::core::result::Result::Err(::vm::binding::undeletable(rt, #property));
                };
                let payload = ::vm::binding::class_ref::<#ty>(rt, &this)?;
                #bind
                let result = #invoke;
                ::vm::binding::IntoReturn::<#marker>::into_return(result, rt).map(|_| ())
            }
        }
    }
}
