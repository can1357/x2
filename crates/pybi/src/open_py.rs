//! `#[native(py, open)]` on an impl block: a Python heap class built from Rust as its
//! upstream class statement builds it (ADR 0218, `vm::binding::PyOpenClass`). Every function
//! of the block is a member, in declaration order:
//!
//! - `this: This` first: a method, whose descriptor accepts any receiver; with
//!   `#[native(class)]`, or named `__init_subclass__` or `__class_getitem__`, a
//!   `classmethod` (`this` is the class); named `__new__`, the `staticmethod` `__new__`
//!   (`this` is the class to make).
//! - No `this`: a `staticmethod`.
//! - `#[getter] fn x` and `#[setter] fn set_x`: the `property` `x`.
//! - `#[native(attr)] fn x(rt: &mut Rt) -> R`: the data attribute `x`, the function's result
//!   when the class is built.
//!
//! An impl block named `name = ""` is never built: its static members are a port's module
//! functions, made with `objects::descr::new_native_function` and bound as `name()`.
//!
//! Arguments bind as the Python function of the member's `signature = "(self, a, b=1, *,
//! c)"` binds them (`vm::binding::bind`), with Python's error messages; without one the
//! signature is the Rust parameter names, all positional-or-keyword. The receiver is the
//! first parameter. After it, each named parameter is one Rust parameter in order, a
//! parameter with a default an `Option` (`None` when not passed); `*args` is a trailing
//! `&[Value]`, `**kwargs` a last `Value` parameter (the dict).

use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote};
use syn::ext::IdentExt;
use syn::{
    Error, FnArg, GenericArgument, Ident, ImplItem, ImplItemFn, ItemImpl, LitStr, Pat,
    PathArguments, Type,
};

use crate::Policy;
use crate::class::{Role, take};
use crate::options::{ClassRef, Options, doc};

/// A parsed Python signature.
struct Signature {
    /// Every named parameter, receiver first.
    params: Vec<String>,
    positional_only: usize,
    positional: usize,
    /// Per named parameter: whether it has a default.
    defaults: Vec<bool>,
    var_positional: bool,
    var_keyword: bool,
    /// The text as written, for `__text_signature__`.
    text: String,
}

/// Splits the inside of `(...)` at top-level commas, outside brackets and string literals.
fn split_top(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut start, mut quote) = (0_i32, 0, None::<char>);
    let mut chars = text.char_indices();
    while let Some((index, ch)) = chars.next() {
        match (quote, ch) {
            (Some(_), '\\') => {
                chars.next();
            }
            (Some(open), _) if ch == open => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(ch),
            (None, '(' | '[' | '{') => depth += 1,
            (None, ')' | ']' | '}') => depth -= 1,
            (None, ',') if depth == 0 => {
                parts.push(&text[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

/// The position of the first top-level `=` of `part` (a default), outside brackets and
/// strings.
fn default_at(part: &str) -> Option<usize> {
    let (mut depth, mut quote) = (0_i32, None::<char>);
    for (index, ch) in part.char_indices() {
        match (quote, ch) {
            (Some(open), _) if ch == open => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(ch),
            (None, '(' | '[' | '{') => depth += 1,
            (None, ')' | ']' | '}') => depth -= 1,
            (None, '=') if depth == 0 => return Some(index),
            _ => {}
        }
    }
    None
}

fn identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|first| first == '_' || first.is_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_alphanumeric())
}

impl Signature {
    /// Parses `(a, b=1, /, c, *args, d, e=2, **kw)`.
    fn parse(literal: &LitStr) -> syn::Result<Self> {
        let text = literal.value();
        let fail = |message: &str| Err(Error::new_spanned(literal, message));
        let Some(inner) = text.trim().strip_prefix('(').and_then(|rest| rest.strip_suffix(')')) else {
            return fail("a signature is written `(self, a, b=1, *, c)`");
        };
        let mut signature = Self {
            params: Vec::new(),
            positional_only: 0,
            positional: 0,
            defaults: Vec::new(),
            var_positional: false,
            var_keyword: false,
            text: text.trim().to_owned(),
        };
        let mut keyword_only = false;
        let parts = split_top(inner);
        let count = parts.len();
        for (index, part) in parts.into_iter().enumerate() {
            let part = part.trim();
            if part.is_empty() {
                if index + 1 == count && index > 0 {
                    continue;
                }
                if count == 1 {
                    break;
                }
                return fail("an empty parameter");
            }
            if signature.var_keyword {
                return fail("`**kwargs` comes last");
            }
            if part == "/" {
                if keyword_only || signature.positional_only != 0 || signature.params.is_empty() {
                    return fail("`/` follows the positional-only parameters, before `*`");
                }
                signature.positional_only = signature.params.len();
                continue;
            }
            if let Some(name) = part.strip_prefix("**") {
                let name = name.split(':').next().unwrap_or_default().trim();
                if !identifier(name) {
                    return fail("`**` names the keywords' dict");
                }
                signature.var_keyword = true;
                continue;
            }
            if let Some(name) = part.strip_prefix('*') {
                if keyword_only {
                    return fail("one `*` per signature");
                }
                keyword_only = true;
                signature.positional = signature.params.len();
                let name = name.split(':').next().unwrap_or_default().trim();
                if !name.is_empty() {
                    if !identifier(name) {
                        return fail("`*` names the extra positional arguments' tuple");
                    }
                    signature.var_positional = true;
                }
                continue;
            }
            let (head, default) = match default_at(part) {
                Some(at) => (&part[..at], true),
                None => (part, false),
            };
            let name = head.split(':').next().unwrap_or_default().trim();
            if !identifier(name) {
                return fail("expected a parameter name");
            }
            if signature.params.iter().any(|seen| seen == name) {
                return fail("a parameter name is given twice");
            }
            if !keyword_only && !default && signature.defaults.iter().any(|&has| has) {
                return fail("a positional parameter without a default follows one with a default");
            }
            signature.params.push(name.to_owned());
            signature.defaults.push(default);
        }
        if !keyword_only {
            signature.positional = signature.params.len();
        }
        if signature.params.len() > 64 {
            return fail("at most 64 named parameters");
        }
        Ok(signature)
    }

    /// The `__text_signature__`: the receiver marked `$` as CPython's builtins mark it.
    fn text_signature(&self, receiver: bool) -> String {
        if !receiver {
            return self.text.clone();
        }
        let inner = &self.text[1..];
        format!("(${})", inner.trim_start().strip_suffix(')').unwrap_or(inner))
    }

    fn defaults_mask(&self) -> u64 {
        self.defaults.iter().enumerate().fold(0, |mask, (index, &has)| if has { mask | (1 << index) } else { mask })
    }
}

/// How a Rust parameter receives its bound value.
enum Conversion {
    /// `FromArg`/`ValidateArg` of the type.
    Value,
    /// `Option<T>`: `None` for a parameter that was not passed.
    Optional,
    /// `&T`: another native object's payload.
    Payload,
}

/// A parsed Rust parameter list of a member.
struct Params {
    this: bool,
    runtime: bool,
    fixed: Vec<(String, Conversion)>,
    rest: bool,
    /// A fixed parameter other than `Value`, `Option<Value>` or a payload: its conversion may
    /// run Python under the coercing policy.
    converts: bool,
}

/// The `T` of `Option<T>`.
fn optional(ty: &Type) -> Option<&Type> {
    let Type::Path(path) = ty else { return None };
    let last = path.path.segments.last().filter(|last| last.ident == "Option")?;
    let PathArguments::AngleBracketed(arguments) = &last.arguments else { return None };
    match arguments.args.first() {
        Some(GenericArgument::Type(inner)) if arguments.args.len() == 1 => Some(inner),
        _ => None,
    }
}

fn named(ty: &Type, name: &str) -> bool {
    matches!(ty, Type::Path(path) if path.qself.is_none()
        && path.path.segments.last().is_some_and(|s| s.ident == name && s.arguments.is_empty()))
}

impl Params {
    fn parse(function: &ImplItemFn) -> syn::Result<Self> {
        let sig = &function.sig;
        if sig.asyncness.is_some() || sig.unsafety.is_some() || sig.abi.is_some() || !sig.generics.params.is_empty() || sig.variadic.is_some() {
            return Err(Error::new_spanned(sig, "a native entry requires a safe, synchronous, non-generic Rust function"));
        }
        let mut params = Self { this: false, runtime: false, fixed: Vec::new(), rest: false, converts: false };
        let count = sig.inputs.len();
        for (index, input) in sig.inputs.iter().enumerate() {
            let FnArg::Typed(arg) = input else {
                return Err(Error::new_spanned(input, "an open class has no payload: take `this: This`, not `self`"));
            };
            if let Some(attr) = arg.attrs.first() {
                return Err(Error::new_spanned(attr, "attributes on native parameters are not supported"));
            }
            let name = match &*arg.pat {
                Pat::Ident(pat) => pat.ident.unraw().to_string(),
                other => return Err(Error::new_spanned(other, "name the parameter: it is the Python parameter's name")),
            };
            match &*arg.ty {
                ty if named(ty, "This") => {
                    if index != 0 {
                        return Err(Error::new_spanned(arg, "`this: This` comes first"));
                    }
                    params.this = true;
                }
                Type::Reference(reference) if reference.mutability.is_some() => {
                    if !params.fixed.is_empty() || params.runtime || !named(&reference.elem, "Rt") {
                        return Err(Error::new_spanned(reference, "the only `&mut` parameter is `&mut Rt`, after `this`"));
                    }
                    params.runtime = true;
                }
                Type::Reference(reference) => match &*reference.elem {
                    Type::Slice(slice) if index + 1 == count && named(&slice.elem, "Value") => params.rest = true,
                    Type::Slice(_) => {
                        return Err(Error::new_spanned(reference, "the only slice parameter is a trailing `&[Value]` (`*args`)"));
                    }
                    elem if named(elem, "str") => {
                        return Err(Error::new_spanned(reference, "take `Gc<Str>`: the VM string is used in place"));
                    }
                    _ => params.fixed.push((name, Conversion::Payload)),
                },
                ty => {
                    let (inner, conversion) = match optional(ty) {
                        Some(inner) => (inner, Conversion::Optional),
                        None => (ty, Conversion::Value),
                    };
                    params.converts |= !named(inner, "Value");
                    params.fixed.push((name, conversion));
                }
            }
        }
        Ok(params)
    }

    /// The signature the Rust parameters spell: `(receiver, a, b, *rest)`, all positional or
    /// keyword, no defaults.
    fn implied(&self, receiver: Option<&str>, function: &ImplItemFn) -> syn::Result<Signature> {
        if self.fixed.iter().any(|(_, conversion)| matches!(conversion, Conversion::Optional)) {
            return Err(Error::new_spanned(&function.sig, "an `Option` parameter has an upstream default: give the member's `signature = \"(...)\"`"));
        }
        let mut params: Vec<String> = receiver.map(str::to_owned).into_iter().collect();
        params.extend(self.fixed.iter().map(|(name, _)| name.clone()));
        let mut parts = params.clone();
        if self.rest {
            let name = function.sig.inputs.last().and_then(|input| match input {
                FnArg::Typed(arg) => match &*arg.pat {
                    Pat::Ident(pat) => Some(pat.ident.unraw().to_string()),
                    _ => None,
                },
                FnArg::Receiver(_) => None,
            }).unwrap_or_else(|| "args".to_owned());
            parts.push(format!("*{name}"));
        }
        Ok(Signature {
            positional: params.len(),
            defaults: vec![false; params.len()],
            params,
            positional_only: 0,
            var_positional: self.rest,
            var_keyword: false,
            text: format!("({})", parts.join(", ")),
        })
    }
}

/// What a member is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Method,
    ClassMethod,
    New,
    Static,
    Getter,
    Setter,
    Attr,
    /// `same = "name"`: the namespace entry of an earlier member, bound again here.
    Same,
}

struct Member {
    kind: Kind,
    function: Ident,
    /// The Python name (the property's for a setter).
    name: String,
    aliases: Vec<LitStr>,
    /// The earlier member a [`Kind::Same`] member binds again.
    same: Option<String>,
    /// `leaf(...)`: the effects the body declares besides its binder's.
    leaf: Option<Vec<Ident>>,
    doc: Option<String>,
    params: Params,
    signature: Signature,
    policy: Policy,
    cfg: Vec<syn::Attribute>,
}

impl Member {
    fn parse(function: &mut ImplItemFn, policy: Policy) -> syn::Result<Self> {
        let (role, options) = take(&mut function.attrs)?;
        let sig = &function.sig;
        let fail = |message: &str| Err(Error::new_spanned(sig, message));
        if options.hidden || options.enumerable || options.setup || options.renames().js.is_some() {
            return fail("`hidden`, `enumerable`, `setup` and `js` belong to JavaScript open classes");
        }
        let params = Params::parse(function)?;
        let rust = sig.ident.unraw().to_string();
        let kind = match role {
            Some(Role::Constructor) => return fail("a Python open class has no `#[constructor]`: name the method `__init__` (or `__new__`)"),
            Some(Role::Getter) if !params.this || !params.fixed.is_empty() || params.rest => {
                return fail("a getter takes `this: This` and no other Python parameter");
            }
            Some(Role::Setter) if !params.this || params.fixed.len() != 1 || params.rest => {
                return fail("a setter takes `this: This` and the new value");
            }
            Some(Role::Getter) => Kind::Getter,
            Some(Role::Setter) => Kind::Setter,
            Some(_) => unreachable!("`take` reads constructor, getter and setter only"),
            None if options.same.is_some() => {
                let other = options.attr || options.class || options.signature.is_some() || options.doc.is_some() || options.leaf.is_some();
                if params.this || params.runtime || !params.fixed.is_empty() || params.rest || other {
                    return fail("a `same` member is a name only: `fn alias() {}`, nothing else");
                }
                Kind::Same
            }
            None if options.attr => {
                if params.this || !params.fixed.is_empty() || params.rest {
                    return fail("an `attr` member takes at most `&mut Rt`: its result is the attribute's value");
                }
                Kind::Attr
            }
            None if options.class && !params.this => return fail("a `classmethod` takes the class as `this: This`"),
            None if options.class => Kind::ClassMethod,
            None if params.this => Kind::Method,
            None => Kind::Static,
        };
        if (options.attr && kind != Kind::Attr) || (options.class && kind != Kind::ClassMethod) {
            return fail("`attr` and `class` mark one kind of member each");
        }
        if options.leaf.is_some() && kind == Kind::Attr {
            return fail("an attribute is a value, not a call: it has no `leaf`");
        }
        // `allocates` and `throws` are the binder's own effects: always declared.
        if options.leaf.is_some() && params.converts && matches!(options.policy.unwrap_or(policy), Policy::Coerce) {
            return fail("a leaf runs no Python: take `Value`, `Option<Value>` or `&T` parameters, or `validate` them");
        }
        if options.doc.is_some() && matches!(kind, Kind::Attr | Kind::Setter) {
            return fail("an attribute has no `__doc__` of its own, and a property's is its getter's");
        }
        let name = match kind {
            Kind::Setter => match rust.strip_prefix("set_") {
                Some(property) if !property.is_empty() => property.to_owned(),
                _ => return fail("name a setter `set_<property>`, after the getter `<property>`"),
            },
            _ => options.renames().py.map_or(rust, |rename| rename.value()),
        };
        if kind == Kind::Setter && options.renames().py.is_some() {
            return fail("a setter follows its getter's name: rename the getter");
        }
        // What `type.__new__` makes of these names when they are plain functions.
        let kind = match (kind, name.as_str()) {
            (Kind::Method, "__new__") => Kind::New,
            (Kind::Method, "__init_subclass__" | "__class_getitem__") => Kind::ClassMethod,
            _ => kind,
        };
        if !options.aliases.is_empty() && !matches!(kind, Kind::Method | Kind::ClassMethod | Kind::Static | Kind::Attr) {
            return fail("only a method or an attribute has aliases");
        }
        let receiver = match kind {
            Kind::Method | Kind::Getter | Kind::Setter => Some("self"),
            Kind::ClassMethod | Kind::New => Some("cls"),
            Kind::Static | Kind::Attr | Kind::Same => None,
        };
        let signature = match &options.signature {
            Some(text) if matches!(kind, Kind::Getter | Kind::Setter | Kind::Attr) => {
                return Err(Error::new_spanned(text, "a property or attribute has no signature"));
            }
            Some(text) => {
                let parsed = Signature::parse(text)?;
                let named = parsed.params.len() - usize::from(receiver.is_some());
                if receiver.is_some() && (parsed.params.is_empty() || parsed.positional == 0) {
                    return Err(Error::new_spanned(text, "the receiver is the first positional parameter"));
                }
                if named + usize::from(parsed.var_keyword) != params.fixed.len() || parsed.var_positional != params.rest {
                    return Err(Error::new_spanned(text, "each named parameter after the receiver is one Rust parameter, `*args` a trailing `&[Value]`, `**kwargs` a last `Value`"));
                }
                let offset = usize::from(receiver.is_some());
                for (index, (rust_name, conversion)) in params.fixed.iter().enumerate().take(named) {
                    let has = parsed.defaults[index + offset];
                    if has != matches!(conversion, Conversion::Optional) {
                        let message = format!("`{rust_name}` is an `Option` exactly when its Python parameter has a default");
                        return Err(Error::new_spanned(text, message));
                    }
                }
                parsed
            }
            None => params.implied(receiver, function)?,
        };
        Ok(Self {
            kind,
            function: function.sig.ident.clone(),
            name,
            aliases: options.aliases,
            same: options.same.as_ref().map(LitStr::value),
            leaf: options.leaf.clone(),
            doc: options.doc.as_ref().map(LitStr::value).or_else(|| doc(&function.attrs)),
            params,
            signature,
            policy: options.policy.unwrap_or(policy),
            cfg: function.attrs.iter().filter(|attr| attr.path().is_ident("cfg")).cloned().collect(),
        })
    }

    /// The `NativeFn::Keywords` entry: binds the call to the signature, converts, calls.
    fn entry(&self, ty: &Type, qualname: &str) -> TokenStream {
        let signature = &self.signature;
        let receiver = !matches!(self.kind, Kind::Static);
        let count = signature.params.len();
        let params = &signature.params;
        let (positional_only, positional) = (signature.positional_only as u16, signature.positional as u16);
        let defaults = signature.defaults_mask();
        let (var_positional, var_keyword) = (signature.var_positional, signature.var_keyword);
        // `name = ""` declares a port's module functions: they bind as `name()`, unqualified.
        let qualified = if qualname.is_empty() { self.name.clone() } else { format!("{qualname}.{}", self.name) };
        let offset = usize::from(receiver);
        let marker = quote!(::vm::binding::Python);
        let mut binds = Vec::new();
        let mut actual = Vec::new();
        if self.params.this {
            actual.push(quote!(::vm::binding::This::new(bound.params[0]),));
        }
        if self.params.runtime {
            actual.push(quote!(rt,));
        }
        let named = count - offset;
        for (index, (_, conversion)) in self.params.fixed.iter().enumerate() {
            let arg = format_ident!("arg{index}");
            let read = if index < named {
                let at = index + offset;
                quote!(bound.params[#at])
            } else {
                quote!(bound.keywords)
            };
            let convert = match self.policy {
                Policy::Coerce => quote!(::vm::binding::FromArg::<#marker>::from_arg),
                Policy::Validate => quote!(::vm::binding::ValidateArg::<#marker>::validate_arg),
            };
            binds.push(match conversion {
                Conversion::Value => quote!(let #arg = #convert(rt, #read)?;),
                Conversion::Optional => quote! {
                    let #arg = {
                        let value: ::vm::binding::Value = #read;
                        if value.is_missing() {
                            ::core::option::Option::None
                        } else {
                            ::core::option::Option::Some(#convert(rt, value)?)
                        }
                    };
                },
                Conversion::Payload => {
                    let slot = format_ident!("arg{index}_slot");
                    quote! {
                        let #slot: ::vm::binding::Value = #read;
                        let #arg = ::vm::binding::class_arg::<#marker, _>(rt, &#slot)?;
                    }
                }
            });
            actual.push(quote!(#arg,));
        }
        if self.params.rest {
            actual.push(quote!(bound.rest));
        }
        let function = &self.function;
        let this = if receiver { quote!(this) } else { quote!(_) };
        let receiver_value = if receiver { quote!(this) } else { quote!(::vm::binding::Value::NONE) };
        let uses = self.params.this || !self.params.fixed.is_empty() || self.params.rest;
        let bound = if uses { quote!(bound) } else { quote!(_) };
        quote! {
            ::vm::binding::NativeFn::Keywords(|rt, #this, args, kwnames| {
                static SIGNATURE: ::vm::binding::Signature = ::vm::binding::Signature {
                    qualname: #qualified,
                    receiver: #receiver,
                    params: &[#(#params),*],
                    positional_only: #positional_only,
                    positional: #positional,
                    defaults: #defaults,
                    var_positional: #var_positional,
                    var_keyword: #var_keyword,
                };
                let #bound = ::vm::binding::bind::<#count>(rt, &SIGNATURE, #receiver_value, args, kwnames)?;
                #(#binds)*
                let result = <#ty>::#function(#(#actual)*);
                ::vm::binding::IntoReturn::<#marker>::into_return(result, rt)
            })
        }
    }

    /// The `MethodDef` expression of this member (not an attribute).
    fn def(&self, ty: &Type, qualname: &str) -> TokenStream {
        let name = &self.name;
        let entry = self.entry(ty, qualname);
        // Without `#[native(leaf)]` the member stands for Python source that may run Python:
        // compiled code still calls its body directly, as such a call (`CALLBACKS`).
        let leaf = self.leaf.as_deref().map_or_else(
            || quote!(.as_leaf(::vm::binding::SigEffects::CALLBACKS.union(::vm::binding::SigEffects::THROWS))),
            as_leaf,
        );
        let text = format!(
            "{name}{}\n--\n\n{}",
            self.signature.text_signature(!matches!(self.kind, Kind::Static)),
            self.doc.as_deref().unwrap_or_default()
        );
        let constructor = if self.kind == Kind::Static { quote!(static_method) } else { quote!(method) };
        quote!(::vm::binding::MethodDef::#constructor(#name, #entry).with_doc(#text).with_any_receiver() #leaf)
    }

    /// `PY_<FUNCTION>`: the constant naming this member's definition.
    fn constant(&self) -> Ident {
        format_ident!("PY_{}", self.function.unraw().to_string().to_uppercase())
    }
}

/// A base or metaclass reference as a `PyBase`.
fn class_ref(reference: &ClassRef) -> syn::Result<TokenStream> {
    Ok(match reference {
        ClassRef::Type(path) => quote!(::vm::binding::PyBase::Class(|vm| <#path>::PY.install(vm))),
        ClassRef::Import(text) => {
            let value = text.value();
            let (module, name) = match value.split_once(':') {
                Some(split) => split,
                None => value.rsplit_once('.').ok_or_else(|| Error::new_spanned(text, "write \"module.Name\" or \"package.module:Outer.Inner\""))?,
            };
            if module.is_empty() || name.is_empty() {
                return Err(Error::new_spanned(text, "write \"module.Name\" or \"package.module:Outer.Inner\""));
            }
            quote!(::vm::binding::PyBase::Import { module: #module, name: #name })
        }
    })
}

/// The impl block of a Python open class: every function a member, and the class `Type::PY`.
pub fn methods(options: Options, mut item: ItemImpl) -> syn::Result<TokenStream> {
    let ty = (*item.self_ty).clone();
    if options.renames().py.is_some() {
        return Err(Error::new_spanned(&ty, "name an open class with `name = \"...\"`"));
    }
    if options.extends.is_some() || options.base.is_some() {
        return Err(Error::new_spanned(&ty, "a Python open class lists its `bases = [...]`"));
    }
    let module = options.module.ok_or_else(|| Error::new_spanned(&ty, "an open class needs `module = \"...\"`"))?;
    let qualname = match options.name {
        Some(name) => name.value(),
        None => match &ty {
            Type::Path(path) => path.path.segments.last().map(|segment| segment.ident.unraw().to_string()),
            _ => None,
        }
        .ok_or_else(|| Error::new_spanned(&ty, "name the class with `name = \"...\"`"))?,
    };
    let policy = options.policy.unwrap_or(Policy::Coerce);
    let mut members = Vec::new();
    for entry in &mut item.items {
        if let ImplItem::Fn(function) = entry {
            members.push(Member::parse(function, policy)?);
        }
    }
    let mut constants = Vec::new();
    let mut entries = Vec::new();
    for member in &members {
        let cfg = &member.cfg;
        let name = &member.name;
        let aliases = &member.aliases;
        if !matches!(member.kind, Kind::Attr | Kind::Same) {
            let constant = member.constant();
            let def = member.def(&ty, &qualname);
            let text = format!("The definition of `{qualname}.{name}`, which a lookup's `Found::is` compares.");
            constants.push(quote! {
                #(#cfg)*
                #[doc = #text]
                #[allow(dead_code, reason = "a port compares only the definitions it runs directly")]
                pub const #constant: &'static ::vm::binding::MethodDef = {
                    static DEF: ::vm::binding::MethodDef = #def;
                    &DEF
                };
            });
        }
        let constant = member.constant();
        let kind = match member.kind {
            Kind::Setter => continue,
            // A `static` cannot name `Self`.
            Kind::Method => quote!(::vm::binding::PyMemberKind::Method(<#ty>::#constant)),
            Kind::ClassMethod => quote!(::vm::binding::PyMemberKind::ClassMethod(<#ty>::#constant)),
            Kind::New => quote!(::vm::binding::PyMemberKind::New(<#ty>::#constant)),
            Kind::Static => quote!(::vm::binding::PyMemberKind::Static(<#ty>::#constant)),
            Kind::Getter => {
                let set = members
                    .iter()
                    .find(|setter| setter.kind == Kind::Setter && setter.name == member.name)
                    .map_or_else(
                        || quote!(::core::option::Option::None),
                        |setter| {
                            let constant = setter.constant();
                            quote!(::core::option::Option::Some(<#ty>::#constant))
                        },
                    );
                quote!(::vm::binding::PyMemberKind::Property { get: <#ty>::#constant, set: #set })
            }
            Kind::Same => {
                let target = member.same.as_deref().unwrap_or_default();
                if !members.iter().take_while(|earlier| !core::ptr::eq(*earlier, member)).any(|earlier| {
                    earlier.name == target || earlier.aliases.iter().any(|alias| alias.value() == target)
                }) {
                    let message = format!("no earlier member is named `{target}`");
                    return Err(Error::new_spanned(&member.function, message));
                }
                quote!(::vm::binding::PyMemberKind::Same(#target))
            }
            Kind::Attr => {
                let function = &member.function;
                let runtime = member.params.runtime.then(|| quote!(rt));
                quote! {
                    ::vm::binding::PyMemberKind::Value(|rt| {
                        let result = <#ty>::#function(#runtime);
                        ::vm::binding::IntoReturn::<::vm::binding::Python>::into_return(result, rt)
                    })
                }
            }
        };
        entries.push(quote! {
            #(#cfg)*
            ::vm::binding::PyMember { name: #name, aliases: &[#(#aliases),*], kind: #kind }
        });
    }
    for setter in members.iter().filter(|member| member.kind == Kind::Setter) {
        if !members.iter().any(|getter| getter.kind == Kind::Getter && getter.name == setter.name) {
            let message = format!("no `#[getter] fn {}` for this setter", setter.name);
            return Err(Error::new_spanned(&setter.function, message));
        }
    }
    let class_doc = options.doc.as_ref().map(LitStr::value).or_else(|| doc(&item.attrs)).map_or_else(
        || quote!(::core::option::Option::None),
        |text| quote!(::core::option::Option::Some(#text)),
    );
    let firstlineno = options.firstlineno.map_or_else(
        || quote!(::core::option::Option::None),
        |line| quote!(::core::option::Option::Some(#line)),
    );
    let bases = options.bases.unwrap_or_default().iter().map(class_ref).collect::<syn::Result<Vec<_>>>()?;
    let metaclass = if let Some(reference) = &options.metaclass {
        let reference = class_ref(reference)?;
        quote!(::core::option::Option::Some(#reference))
    } else {
        quote!(::core::option::Option::None)
    };
    // A `same` member is a name only: its stub function does not stay in the block.
    let stubs: Vec<&Ident> = members.iter().filter(|member| member.kind == Kind::Same).map(|member| &member.function).collect();
    item.items.retain(|entry| !matches!(entry, ImplItem::Fn(function) if stubs.contains(&&function.sig.ident)));
    let fields = options.fields.unwrap_or_default();
    let qualname = LitStr::new(&qualname, Span::call_site());
    // The class's own doc comment is its `__doc__`, not the block's documentation.
    item.attrs.retain(|attr| !attr.path().is_ident("doc"));
    Ok(quote! {
        #item
        impl #ty {
            #(#constants)*

            /// The Python class; `create` builds it in an interpreter, `install` returns the
            /// interpreter's current one.
            pub const PY: &'static ::vm::binding::PyOpenClass = {
                static CLASS: ::vm::binding::PyOpenClass = ::vm::binding::PyOpenClass::new(
                    #module,
                    #qualname,
                    #class_doc,
                    #firstlineno,
                    &[#(#bases),*],
                    #metaclass,
                    &[#(#fields),*],
                    &[#(#entries),*],
                );
                &CLASS
            };
        }
    })
}

/// The `.as_leaf(...)` call a member's `leaf(...)` option adds to its `MethodDef`: the binder
/// raises argument errors (allocating them) besides what the body declares.
pub(crate) fn as_leaf(effects: &[Ident]) -> TokenStream {
    let effects = effects.iter().map(|effect| match effect.to_string().as_str() {
        "reads" => quote!(.union(::vm::binding::SigEffects::READS)),
        "writes" => quote!(.union(::vm::binding::SigEffects::WRITES)),
        _ => quote!(),
    });
    quote! {
        .as_leaf(::vm::binding::SigEffects::ALLOCATES.union(::vm::binding::SigEffects::THROWS) #(#effects)*)
    }
}
