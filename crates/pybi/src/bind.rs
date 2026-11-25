//! Binds a Rust signature to a native call window: argument reads, conversions, the call.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::ext::IdentExt;
use syn::{
    Error, FnArg, GenericArgument, Ident, LitStr, Pat, PathArguments, ReturnType, Signature, Type,
};

use crate::{Language, Policy};

/// How a fixed positional parameter reaches the Rust function.
#[derive(Clone, Copy)]
enum Param {
    /// An owned Rust value, converted or validated from the guest value.
    Value,
    /// `&T`: another native object's payload, borrowed in place.
    Payload,
}

/// A parsed parameter list.
pub struct Params {
    fixed: Vec<(Param, String)>,
    /// Starts with `&self`.
    pub receiver: bool,
    /// Takes `this: This` (after `&self`, before `&mut Rt`): the receiver as a value.
    pub this: bool,
    /// Takes `&mut Rt` before the positional parameters.
    runtime: bool,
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

/// What becomes of the Rust return value.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Returns {
    /// Converted with `IntoReturn`.
    Value,
    /// `&Self`: the receiver itself, as chaining methods return it.
    Receiver { fallible: bool },
    /// `Self`: a new instance of the class.
    Instance { fallible: bool },
    /// A constructor's `Self` in the `__new__` of a sealed class, whose receiver is the
    /// class being constructed.
    Construct { fallible: bool },
    /// A constructor's `Self` in the `__init__` of a subclassable class, whose receiver is
    /// the instance being initialized.
    Initialize { fallible: bool },
}

fn named(ty: &Type, name: &str) -> bool {
    matches!(ty, Type::Path(path) if path.qself.is_none()
        && path.path.segments.last().is_some_and(|s| s.ident == name && s.arguments.is_empty()))
}

/// `T` of a `PyResult<T>`.
fn fallible(ty: &Type) -> Option<&Type> {
    let Type::Path(path) = ty else { return None };
    let last = path
        .path
        .segments
        .last()
        .filter(|last| last.ident == "PyResult")?;
    let PathArguments::AngleBracketed(arguments) = &last.arguments else {
        return None;
    };
    match arguments.args.first() {
        Some(GenericArgument::Type(inner)) if arguments.args.len() == 1 => Some(inner),
        _ => None,
    }
}

impl Returns {
    /// Classifies `output` for a function of `this`'s impl block (`None`: a free function,
    /// whose result is always converted).
    pub fn parse(output: &ReturnType, this: Option<&Type>) -> Self {
        let (ReturnType::Type(_, ty), Some(this)) = (output, this) else {
            return Self::Value;
        };
        let (inner, fallible) = fallible(ty).map_or((&**ty, false), |inner| (inner, true));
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
            || !sig.generics.params.is_empty()
            || sig.variadic.is_some()
        {
            return Err(Error::new_spanned(
                sig,
                "a native entry requires a safe, synchronous, non-generic Rust function",
            ));
        }
        let mut params = Self {
            fixed: Vec::new(),
            receiver: false,
            this: false,
            runtime: false,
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
            let kind = match &*arg.ty {
                Type::Reference(reference) if reference.mutability.is_some() => {
                    if index != 0 || !named(&reference.elem, "Rt") {
                        return Err(Error::new_spanned(
                            reference,
                            "the only `&mut` parameter is a leading `&mut Rt`",
                        ));
                    }
                    params.runtime = true;
                    continue;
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
                    _ => Param::Payload,
                },
                _ => Param::Value,
            };
            params.fixed.push((kind, name));
        }
        if params.fixed.len() >= usize::from(u16::MAX) {
            return Err(Error::new_spanned(
                &sig.inputs,
                "too many native parameters",
            ));
        }
        Ok(params)
    }

    /// The number of fixed positional parameters.
    pub const fn count(&self) -> u16 {
        self.fixed.len() as u16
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

    /// CPython's text signature of these parameters after `first` (`$module`, `$self`,
    /// `$type`): everything is positional-only.
    pub fn signature(&self, first: Option<&str>) -> String {
        let mut parts: Vec<String> = first.map(str::to_owned).into_iter().collect();
        parts.extend(self.fixed.iter().map(|(_, name)| name.clone()));
        if !parts.is_empty() {
            parts.push("/".to_owned());
        }
        parts.extend(self.rest.iter().map(|rest| format!("*{rest}")));
        format!("({})", parts.join(", "))
    }

    /// Statements binding `arg` from the guest value `read`.
    fn bind(
        kind: Param,
        lang: Language,
        policy: Policy,
        arg: &Ident,
        read: &TokenStream,
    ) -> TokenStream {
        let marker = lang.marker();
        match (kind, policy) {
            (Param::Value, Policy::Coerce) => {
                quote!(let #arg = ::vm::binding::FromArg::<#marker>::from_arg(rt, #read)?;)
            }
            (Param::Value, Policy::Validate) => {
                quote!(let #arg = ::vm::binding::ValidateArg::<#marker>::validate_arg(rt, #read)?;)
            }
            (Param::Payload, _) => {
                let slot = format_ident!("{}_slot", arg);
                quote! {
                    let #slot: ::vm::binding::Value = #read;
                    let #arg = ::vm::binding::class_arg::<#marker, _>(rt, &#slot)?;
                }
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
        let args = self.args();
        let direct = match (lang, count, self.variadic(), source) {
            (_, _, _, Receiver::FirstArgument | Receiver::Initializer) => None,
            (Language::Python, 0, false, _) => Some(quote!(NoArgs)),
            (Language::Python, 1, false, _) => Some(quote!(OneArg)),
            (Language::JavaScript, 0, false, _) => Some(quote!(JsNoArgs)),
            (Language::JavaScript, 1, false, _) => Some(quote!(JsOneArg)),
            (Language::JavaScript, 2, false, _) => Some(quote!(JsTwoArgs)),
            _ => None,
        };
        let binds = self
            .fixed
            .iter()
            .zip(&args)
            .enumerate()
            .map(|(index, (&(kind, _), arg))| {
                let read = match (direct.is_some(), lang) {
                    (true, _) => quote!(#arg),
                    (false, Language::Python) => quote!(argv[#index]),
                    (false, Language::JavaScript) => {
                        quote!(argv.get(#index).copied().unwrap_or(::vm::binding::Value::UNDEFINED))
                    }
                };
                Self::bind(kind, lang, policy, arg, &read)
            });
        let receiver = self.this.then(|| quote!(::vm::binding::This::new(this),));
        let runtime = self.runtime.then(|| quote!(rt,));
        let rest = self.variadic().then(|| {
            let start = usize::from(count);
            match lang {
                _ if start == 0 => quote!(argv),
                Language::Python => quote!(&argv[#start..]),
                Language::JavaScript => quote!(argv.get(#start..).unwrap_or_default()),
            }
        });
        let actual = quote!(#receiver #runtime #(#args,)* #rest);
        let (payload, call) = match target {
            Target::Function(name) => (None, quote!(super::#name(#actual))),
            Target::Associated { ty, name } if self.receiver => (
                Some(quote!(let payload = ::vm::binding::class_ref::<#ty>(rt, &this)?;)),
                quote!(<#ty>::#name(payload, #actual)),
            ),
            Target::Associated { ty, name } => (None, quote!(<#ty>::#name(#actual))),
        };
        let (finish, class) = match (returns, target) {
            (Returns::Receiver { fallible }, Target::Associated { ty, .. }) => {
                let propagate = fallible.then(|| quote!(?));
                (
                    quote!({ let _: &#ty = result #propagate; ::core::result::Result::Ok(this) }),
                    true,
                )
            }
            // `CLASS` is the static of the class this entry is in.
            (Returns::Instance { fallible }, Target::Associated { ty, .. }) => {
                let propagate = fallible.then(|| quote!(?));
                (
                    quote!(::vm::binding::class_instance::<#ty>(rt, &CLASS, result #propagate)),
                    false,
                )
            }
            (Returns::Construct { fallible }, Target::Associated { ty, .. }) => {
                let propagate = fallible.then(|| quote!(?));
                (
                    quote!(::vm::binding::class_alloc::<#ty>(rt, this, result #propagate)),
                    true,
                )
            }
            (Returns::Initialize { fallible }, Target::Associated { ty, .. }) => {
                let propagate = fallible.then(|| quote!(?));
                (
                    quote!(::vm::binding::class_init::<#ty>(rt, this, result #propagate)),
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
            let result = #call;
            #finish
        }};
        if let Some(variant) = direct {
            quote!(::vm::binding::NativeFn::#variant(|rt, #this, #(#args),*| #body))
        } else {
            let (min, max) = match lang {
                Language::Python if self.variadic() => {
                    (count, quote!(::vm::binding::NativeFn::VARARGS))
                }
                Language::Python => (count, quote!(#count)),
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
        let runtime = self.runtime.then(|| quote!(, rt));
        let rest = self.variadic().then(|| quote!(, &[]));
        quote! {
            |rt, this| {
                let payload = ::vm::binding::class_ref::<#ty>(rt, &this)?;
                let result = <#ty>::#name(payload #runtime #rest);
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
        let receiver = self.this.then(|| quote!(::vm::binding::This::new(this),));
        let runtime = self.runtime.then(|| quote!(rt,));
        let value = format_ident!("value");
        let bind = Self::bind(self.fixed[0].0, lang, policy, &value, &quote!(value));
        quote! {
            |rt, this, value| {
                let ::core::option::Option::Some(value) = value else {
                    return ::core::result::Result::Err(::vm::binding::undeletable(rt, #property));
                };
                let payload = ::vm::binding::class_ref::<#ty>(rt, &this)?;
                #bind
                let result = <#ty>::#name(payload, #receiver #runtime value);
                ::vm::binding::IntoReturn::<#marker>::into_return(result, rt).map(|_| ())
            }
        }
    }
}
