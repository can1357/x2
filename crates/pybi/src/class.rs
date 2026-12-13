//! `#[native]` on a struct and on its impl block: a Rust type as a guest class.

use proc_macro2::TokenStream;
use quote::{ToTokens, quote};
use syn::ext::IdentExt;
use syn::{
    Attribute, DeriveInput, Error, Fields, GenericArgument, Ident, ImplItem, ImplItemFn, ItemImpl,
    ItemStruct, LitStr, Meta, PathArguments, ReturnType, Type,
};

use crate::bind::{Params, Returns, Target};
use crate::options::{Exports, FieldOptions, Options, Scope, camel, doc};
use crate::{Language, Policy, payload, schema};

/// Storage wrapper around a payload field declared with `#[native(get, ...)]`.
enum FieldStorage<'a> {
    Plain(&'a Type),
    Cell(&'a Type),
    Slot,
}

fn classify_storage(ty: &Type) -> FieldStorage<'_> {
    if let Type::Path(path) = ty
        && path.qself.is_none()
        && let Some(last) = path.path.segments.last()
    {
        if last.ident == "Slot" && last.arguments.is_empty() {
            return FieldStorage::Slot;
        }
        if last.ident == "Cell"
            && let PathArguments::AngleBracketed(args) = &last.arguments
            && args.args.len() == 1
            && let Some(GenericArgument::Type(inner)) = args.args.first()
        {
            return FieldStorage::Cell(inner);
        }
    }
    FieldStorage::Plain(ty)
}

fn field_kind_tokens(ty: &Type, is_slot: bool) -> TokenStream {
    if is_slot {
        return quote!(::vm::binding::FieldKind::Value);
    }
    if let Type::Path(path) = ty
        && path.qself.is_none()
        && let Some(last) = path.path.segments.last()
    {
        match last.ident.to_string().as_str() {
            "bool" => return quote!(::vm::binding::FieldKind::Bool),
            "u8" => return quote!(::vm::binding::FieldKind::U8),
            "u16" => return quote!(::vm::binding::FieldKind::U16),
            "u32" => return quote!(::vm::binding::FieldKind::U32),
            "i32" => return quote!(::vm::binding::FieldKind::I32),
            "f64" => return quote!(::vm::binding::FieldKind::F64),
            _ => {}
        }
    }
    quote!(::vm::binding::FieldKind::Value)
}

fn is_ident_type(ty: &Type, name: &str) -> bool {
    matches!(ty, Type::Path(path) if path.qself.is_none()
        && path.path.segments.last().is_some_and(|s| s.ident == name && s.arguments.is_empty()))
}

/// Extracts and strips any `#[native(...)]` attribute from a struct field.
fn take_field_options(attrs: &mut Vec<Attribute>) -> syn::Result<Option<FieldOptions>> {
    let mut parsed = None;
    let mut error = None;
    attrs.retain(|attr| {
        if attr.path().segments.last().is_none_or(|last| last.ident != "native") {
            return true;
        }
        let result = match &attr.meta {
            Meta::List(list) if parsed.is_none() => FieldOptions::parse(list.tokens.clone()),
            _ => Err(Error::new_spanned(
                attr,
                "expected one `#[native(get, ...)]` or `#[native(flags(...))]` on a field",
            )),
        };
        match result {
            Ok(opts) => parsed = Some(opts),
            Err(err) => {
                error.get_or_insert(err);
            }
        }
        false
    });
    if let Some(err) = error {
        return Err(err);
    }
    Ok(parsed)
}

/// The struct: its trace, derived from its fields, its class identity, and any declared
/// field accessors (`#[native(get, set)]` / `#[native(flags(...))]`).
pub fn payload(options: TokenStream, mut item: ItemStruct) -> syn::Result<TokenStream> {
    let options = Options::parse(options, Scope::Struct)?;
    let name = item.ident.clone();
    let module = options
        .module
        .unwrap_or_else(|| LitStr::new("builtins", name.span()));
    let class = options
        .name
        .unwrap_or_else(|| LitStr::new(&name.unraw().to_string(), name.span()));
    let text = doc(&item.attrs).map_or_else(
        || quote!(::core::option::Option::None),
        |text| quote!(::core::option::Option::Some(#text)),
    );
    let subclass = options
        .subclass
        .then(|| quote!(const SUBCLASS: ::core::primitive::bool = true;));

    let mut fields_py = Vec::new();
    let mut fields_js = Vec::new();
    let mut field_layouts = Vec::new();

    if let Fields::Named(named) = &mut item.fields {
        for field in &mut named.named {
            let Some(opts) = take_field_options(&mut field.attrs)? else {
                continue;
            };
            let field_ident = field.ident.clone().expect("named field");
            let field_doc = doc(&field.attrs);
            let policy = opts.policy.unwrap_or(Policy::Coerce);
            let storage = classify_storage(&field.ty);

            if let Some(flags) = opts.flags {
                let FieldStorage::Cell(inner) = storage else {
                    return Err(Error::new_spanned(
                        &field.ty,
                        "`#[native(flags(...))]` requires a `Cell<u32>` field",
                    ));
                };
                if !is_ident_type(inner, "u32") {
                    return Err(Error::new_spanned(
                        &field.ty,
                        "`#[native(flags(...))]` requires a `Cell<u32>` field",
                    ));
                }
                let writable = opts.set || !opts.get;
                for flag in flags {
                    let py_name = flag.name.unraw().to_string();
                    let js_name = camel(&py_name);
                    let mask = &flag.mask;
                    let fdoc = flag.doc.as_deref();
                    let doc_builder = fdoc.map(|d| quote!(.with_doc(#d)));
                    let doc_opt = fdoc.map_or_else(
                        || quote!(::core::option::Option::None),
                        |d| quote!(::core::option::Option::Some(#d)),
                    );
                    let make_def = |lang: Language, prop: &str| {
                        let marker = lang.marker();
                        let get = quote! {
                            |rt, this| {
                                let payload = ::vm::binding::class_ref::<#name>(rt, &this)?;
                                ::core::result::Result::Ok(::vm::binding::Value::from_bool(
                                    (payload.#field_ident.get() & (#mask)) != 0
                                ))
                            }
                        };
                        if writable {
                            let convert = match policy {
                                Policy::Coerce => quote!(::vm::binding::FromArg::<#marker>::from_arg),
                                Policy::Validate => quote!(::vm::binding::ValidateArg::<#marker>::validate_arg),
                            };
                            let set = quote! {
                                |rt, this, value| {
                                    let ::core::option::Option::Some(value) = value else {
                                        return ::core::result::Result::Err(::vm::binding::undeletable(rt, #prop));
                                    };
                                    let payload = ::vm::binding::class_ref::<#name>(rt, &this)?;
                                    let flag: ::core::primitive::bool = #convert(rt, value)?;
                                    let bits = payload.#field_ident.get();
                                    payload.#field_ident.set(if flag { bits | (#mask) } else { bits & !(#mask) });
                                    ::core::result::Result::Ok(())
                                }
                            };
                            quote!(::vm::binding::MethodDef::getset(#prop, #get, #set) #doc_builder)
                        } else {
                            quote!(::vm::binding::MethodDef::getter(#prop, #get) #doc_builder)
                        }
                    };
                    fields_py.push(make_def(Language::Python, &py_name));
                    fields_js.push(make_def(Language::JavaScript, &js_name));
                    let write_kind = if writable {
                        quote!(::vm::binding::FieldWrite::Scalar)
                    } else {
                        quote!(::vm::binding::FieldWrite::None)
                    };
                    field_layouts.push(quote! {
                        ::vm::binding::FieldDescriptor {
                            py_name: #py_name,
                            js_name: #js_name,
                            offset: (::vm::binding::NATIVE_HEADER_SIZE
                                + ::core::mem::offset_of!(#name, #field_ident)) as ::core::primitive::u16,
                            kind: ::vm::binding::FieldKind::Flag { mask: #mask },
                            write: #write_kind,
                            doc: #doc_opt,
                        }
                    });
                }
                continue;
            }

            if !opts.get {
                return Err(Error::new_spanned(
                    &field_ident,
                    "a field attribute must declare `get`, `get, set` or `flags(...)`",
                ));
            }
            if opts.set && matches!(storage, FieldStorage::Plain(_)) {
                return Err(Error::new_spanned(
                    &field.ty,
                    "`#[native(set)]` requires a `Cell<T>` or `Slot` field",
                ));
            }
            let rust_name = field_ident.unraw().to_string();
            let py_name = opts
                .py_name
                .as_ref()
                .map_or_else(|| rust_name.clone(), LitStr::value);
            let js_name = opts
                .js_name
                .as_ref()
                .map_or_else(|| camel(&rust_name), LitStr::value);
            let doc_builder = field_doc.as_deref().map(|d| quote!(.with_doc(#d)));
            let doc_opt = field_doc.as_deref().map_or_else(
                || quote!(::core::option::Option::None),
                |d| quote!(::core::option::Option::Some(#d)),
            );

            let make_def = |lang: Language, prop: &str| {
                let marker = lang.marker();
                let get = match &storage {
                    FieldStorage::Plain(_) => quote! {
                        |rt, this| {
                            let payload = ::vm::binding::class_ref::<#name>(rt, &this)?;
                            ::vm::binding::IntoReturn::<#marker>::into_return(payload.#field_ident, rt)
                        }
                    },
                    FieldStorage::Cell(inner)
                        if lang == Language::JavaScript && is_ident_type(inner, "f64") =>
                    {
                        quote! {
                            |rt, this| {
                                let payload = ::vm::binding::class_ref::<#name>(rt, &this)?;
                                ::core::result::Result::Ok(::vm::binding::js_number(payload.#field_ident.get()))
                            }
                        }
                    }
                    FieldStorage::Cell(_) | FieldStorage::Slot => quote! {
                        |rt, this| {
                            let payload = ::vm::binding::class_ref::<#name>(rt, &this)?;
                            ::vm::binding::IntoReturn::<#marker>::into_return(payload.#field_ident.get(), rt)
                        }
                    },
                };
                if !opts.set {
                    return quote!(::vm::binding::MethodDef::getter(#prop, #get) #doc_builder);
                }
                let set = match &storage {
                    FieldStorage::Slot => quote! {
                        |rt, this, value| {
                            let ::core::option::Option::Some(value) = value else {
                                return ::core::result::Result::Err(::vm::binding::undeletable(rt, #prop));
                            };
                            let payload = ::vm::binding::class_ref::<#name>(rt, &this)?;
                            payload.#field_ident.set(rt, ::vm::binding::This::new(this), value);
                            ::core::result::Result::Ok(())
                        }
                    },
                    FieldStorage::Cell(inner) => {
                        let convert = match policy {
                            Policy::Coerce => quote!(::vm::binding::FromArg::<#marker>::from_arg),
                            Policy::Validate => quote!(::vm::binding::ValidateArg::<#marker>::validate_arg),
                        };
                        quote! {
                            |rt, this, value| {
                                let ::core::option::Option::Some(value) = value else {
                                    return ::core::result::Result::Err(::vm::binding::undeletable(rt, #prop));
                                };
                                let payload = ::vm::binding::class_ref::<#name>(rt, &this)?;
                                let value: #inner = #convert(rt, value)?;
                                payload.#field_ident.set(value);
                                ::core::result::Result::Ok(())
                            }
                        }
                    }
                    FieldStorage::Plain(_) => unreachable!("checked above"),
                };
                quote!(::vm::binding::MethodDef::getset(#prop, #get, #set) #doc_builder)
            };

            fields_py.push(make_def(Language::Python, &py_name));
            fields_js.push(make_def(Language::JavaScript, &js_name));

            let (kind_tokens, write_tokens) = match storage {
                FieldStorage::Slot => (
                    field_kind_tokens(&field.ty, true),
                    if opts.set {
                        quote!(::vm::binding::FieldWrite::Barrier)
                    } else {
                        quote!(::vm::binding::FieldWrite::None)
                    },
                ),
                FieldStorage::Cell(inner) => (
                    field_kind_tokens(inner, false),
                    if opts.set {
                        quote!(::vm::binding::FieldWrite::Scalar)
                    } else {
                        quote!(::vm::binding::FieldWrite::None)
                    },
                ),
                FieldStorage::Plain(inner) => (
                    field_kind_tokens(inner, false),
                    quote!(::vm::binding::FieldWrite::None),
                ),
            };
            field_layouts.push(quote! {
                ::vm::binding::FieldDescriptor {
                    py_name: #py_name,
                    js_name: #js_name,
                    offset: (::vm::binding::NATIVE_HEADER_SIZE
                        + ::core::mem::offset_of!(#name, #field_ident)) as ::core::primitive::u16,
                    kind: #kind_tokens,
                    write: #write_tokens,
                    doc: #doc_opt,
                }
            });
        }
    }

    let field_consts = (!field_layouts.is_empty()).then(|| {
        quote! {
            const FIELDS_PY: &'static [::vm::binding::MethodDef] = &[#(#fields_py),*];
            const FIELDS_JS: &'static [::vm::binding::MethodDef] = &[#(#fields_js),*];
            const FIELD_LAYOUT: &'static [::vm::binding::FieldDescriptor] = {
                const {
                    ::core::assert!(
                        ::core::mem::align_of::<#name>() <= ::vm::binding::NATIVE_HEADER_ALIGN,
                        "native payload with declared fields must not be over-aligned",
                    );
                }
                &[#(#field_layouts),*]
            };
        }
    });

    let trace = payload::expand(&syn::parse2::<DeriveInput>(item.to_token_stream())?)?;
    Ok(quote! {
        #item
        #trace
        #[automatically_derived]
        impl ::vm::binding::ClassInfo for #name {
            const MODULE: &'static str = #module;
            const NAME: &'static str = #class;
            const DOC: ::core::option::Option<&'static str> = #text;
            #subclass
            #field_consts
        }
    })
}

/// What a function of the block is exported as.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The class's constructor: no receiver, returns `Self`.
    Constructor,
    /// `&self`.
    Method,
    /// No receiver.
    Static,
    /// No receiver, returns `Self`: a static method that makes an instance of the class.
    Factory,
    /// `#[getter]`: a property read.
    Getter,
    /// `#[setter]`: the write of the property its getter defines.
    Setter,
}

struct Member {
    role: Role,
    function: Ident,
    /// The property of an accessor (`set_x` writes `x`); the Rust name otherwise.
    base: String,
    names: Exports<LitStr>,
    params: Params,
    returns: Returns,
    ret_ty: ReturnType,
    policy: Policy,
    doc: Option<String>,
    cfg: Vec<Attribute>,
}

/// Removes the role and option attributes of a block function and returns what they say.
pub fn take(attrs: &mut Vec<Attribute>) -> syn::Result<(Option<Role>, Options)> {
    let mut role = None;
    let mut options = None;
    let mut error = None;
    attrs.retain(|attr| {
        let path = attr.path();
        let marked = ["constructor", "getter", "setter"].into_iter().position(|name| path.is_ident(name));
        if let Some(index) = marked {
            if role.is_some() || !matches!(attr.meta, Meta::Path(_)) {
                error.get_or_insert_with(|| {
                    Error::new_spanned(attr, "expected one of `#[constructor]`, `#[getter]`, `#[setter]`, without arguments")
                });
            }
            role = Some([Role::Constructor, Role::Getter, Role::Setter][index]);
            return false;
        }
        if path.segments.last().is_none_or(|last| last.ident != "native") {
            return true;
        }
        let parsed = match &attr.meta {
            Meta::Path(_) if options.is_none() => Ok(Options::default()),
            Meta::List(list) if options.is_none() => Options::parse(list.tokens.clone(), Scope::Member),
            _ => Err(Error::new_spanned(attr, "expected one `#[native(...)]`")),
        };
        match parsed {
            Ok(parsed) => options = Some(parsed),
            Err(failure) => {
                error.get_or_insert(failure);
            }
        }
        false
    });
    error.map_or_else(|| Ok((role, options.unwrap_or_default())), Err)
}

impl Member {
    fn parse(
        function: &mut ImplItemFn,
        ty: &Type,
        languages: (bool, bool),
        policy: Policy,
    ) -> syn::Result<Self> {
        let (marked, options) = take(&mut function.attrs)?;
        let sig = &function.sig;
        let name = &sig.ident;
        let params = Params::parse(sig, true)?;
        let returns = Returns::parse(&sig.output, Some(ty));
        let instance = matches!(returns, Returns::Instance { .. });
        let fail = |message: &str| Err(Error::new_spanned(sig, message));
        if !options.aliases.is_empty()
            || options.hidden
            || options.enumerable
            || options.setup
            || options.class
            || options.signature.is_some()
            || options.attr
            || options.doc.is_some()
            || options.same.is_some()
            || options.leaf.is_some()
            || options.reads
            || options.frames
        {
            return fail("`alias`, `hidden`, `enumerable`, `class`, `setup`, `signature`, `attr`, `doc`, `same` and `leaf` belong to open classes");
        }
        if params.this && (!params.receiver || marked.is_some_and(|role| role != Role::Setter)) {
            return fail("in a sealed class, `this: This` follows `&self` in a method or setter: it names the payload's instance");
        }
        let role = match marked {
            Some(Role::Constructor) if params.receiver || !instance => {
                return fail(
                    "a constructor takes no `self` and returns `Self`, `PyResult<Self>` or `Result<Self, Fault>`",
                );
            }
            Some(Role::Getter) if !params.receiver || params.count() != 0 => {
                return fail("a getter takes `&self` and no fixed positional arguments");
            }
            Some(Role::Setter) if !params.receiver || params.count() != 1 || params.variadic() => {
                return fail("a setter takes `&self` and the new value");
            }
            Some(role) => role,
            None if params.receiver => Role::Method,
            None if instance => Role::Factory,
            None => Role::Static,
        };
        if matches!(returns, Returns::Receiver { .. }) && !params.receiver {
            return fail("only a `&self` method can return `&Self`");
        }
        let rust = name.unraw().to_string();
        let base = match role {
            Role::Setter => match rust.strip_prefix("set_") {
                Some(property) if !property.is_empty() => property.to_owned(),
                _ => return fail("name a setter `set_<property>`, after the getter `<property>`"),
            },
            _ => rust,
        };
        let renames = options.renames();
        if role == Role::Setter && (renames.py.is_some() || renames.js.is_some()) {
            return fail("a setter follows its getter's name: rename the getter");
        }
        Ok(Self {
            role,
            names: options.names(&base, name.span(), Some(languages))?,
            base,
            params,
            returns,
            ret_ty: sig.output.clone(),
            policy: options.policy.unwrap_or(policy),
            doc: doc(&function.attrs),
            cfg: function
                .attrs
                .iter()
                .filter(|attr| attr.path().is_ident("cfg"))
                .cloned()
                .collect(),
            function: name.clone(),
        })
    }

    /// The method-table entry of this member in `lang`, if it has one of its own.
    fn entry(&self, lang: Language, ty: &Type, members: &[Self]) -> Option<TokenStream> {
        let export = self.names.get(lang)?;
        let target = Target::Associated {
            ty,
            name: &self.function,
        };
        let callable = || self.params.entry(lang, target, self.policy, self.returns);
        // Python shows the signature and the Rust doc comment; JavaScript needs `length`.
        let described = |first: Option<&str>| match lang {
            Language::Python => {
                let signature = self.params.signature(first);
                let text = self.doc.as_deref().unwrap_or_default();
                let doc = format!("{}{signature}\n--\n\n{text}", export.value());
                quote!(.with_doc(#doc))
            }
            Language::JavaScript => {
                let length = self.params.required();
                quote!(.with_js_length(#length))
            }
        };
        let cfg = &self.cfg;
        let definition = match self.role {
            Role::Setter => return None,
            // Both layouts' halves of construction, `__init__` first: `Class::for_payload`.
            Role::Constructor => {
                let Returns::Instance { fallible } = self.returns else {
                    unreachable!("a constructor returns `Self`");
                };
                let entry = |returns| self.params.entry(lang, target, self.policy, returns);
                let init = entry(Returns::Initialize { fallible });
                let new = entry(Returns::Construct { fallible });
                return Some(quote! {
                    #(#cfg)*
                    ::vm::binding::MethodDef::method("__init__", #init),
                    #(#cfg)*
                    {
                        const NEW: ::vm::binding::MethodDef =
                            if <#ty as ::vm::binding::ClassInfo>::SUBCLASS {
                                ::vm::binding::ALLOCATE
                            } else {
                                ::vm::binding::MethodDef::new(#new)
                            };
                        NEW
                    }
                });
            }
            Role::Method => {
                let (entry, extra) = (callable(), described(Some("$self")));
                quote!(::vm::binding::MethodDef::method(#export, #entry) #extra)
            }
            Role::Static => {
                let (entry, extra) = (callable(), described(None));
                quote!(::vm::binding::MethodDef::static_method(#export, #entry) #extra)
            }
            Role::Factory => {
                let (entry, extra) = (callable(), described(None));
                quote!(::vm::binding::MethodDef::static_method(#export, #entry) #extra)
            }
            Role::Getter => {
                let get = self.params.getter(lang, ty, &self.function);
                let setter = members.iter().find(|member| {
                    member.role == Role::Setter
                        && member.base == self.base
                        && member.names.get(lang).is_some()
                });
                let text = self.doc.as_ref().map(|text| quote!(.with_doc(#text)));
                if let Some(setter) = setter {
                    let params = &setter.params;
                    let set = params.setter(lang, ty, &setter.function, setter.policy, export);
                    quote!(::vm::binding::MethodDef::getset(#export, #get, #set) #text)
                } else {
                    quote!(::vm::binding::MethodDef::getter(#export, #get) #text)
                }
            }
        };
        Some(quote!(#(#cfg)* #definition))
    }

    fn fn_schema(&self, self_name: Option<&str>, with_cfg: bool) -> TokenStream {
        let py_name = self.names.py.as_ref().map_or_else(
            || quote!(::core::option::Option::None),
            |lit| quote!(::core::option::Option::Some(#lit)),
        );
        let js_name = self.names.js.as_ref().map_or_else(
            || quote!(::core::option::Option::None),
            |lit| quote!(::core::option::Option::Some(#lit)),
        );
        let doc_opt = self.doc.as_deref().map_or_else(
            || quote!(::core::option::Option::None),
            |d| quote!(::core::option::Option::Some(#d)),
        );
        let params = self.params.param_schemas(self_name);
        let ret = schema::return_type_ref(&self.ret_ty, self_name);
        let method = self.role == Role::Method;
        let static_method = matches!(self.role, Role::Static | Role::Factory);
        let cfg = with_cfg.then_some(self.cfg.as_slice()).unwrap_or(&[]);
        quote! {
            #(#cfg)*
            ::vm::binding::FnSchema {
                py_name: #py_name,
                js_name: #js_name,
                doc: #doc_opt,
                params: &[#(#params),*],
                ret: #ret,
                method: #method,
                static_method: #static_method,
            }
        }
    }
}

fn of(members: &[Member], role: Role) -> impl Iterator<Item = &Member> {
    members.iter().filter(move |member| member.role == role)
}

/// The impl block: every function exported, and the classes `Type::PY`, `Type::JS`,
/// `Type::SCHEMA` and `Type::EXPORT`, plus `IntoReturn` impls per exported language.
pub fn methods(options: TokenStream, mut item: ItemImpl) -> syn::Result<TokenStream> {
    if let Some((_, path, _)) = &item.trait_ {
        return Err(Error::new_spanned(
            path,
            "`#[native]` exports an inherent impl block, not a trait impl",
        ));
    }
    if !item.generics.params.is_empty() {
        return Err(Error::new_spanned(
            &item.generics,
            "a guest class wraps one concrete Rust type",
        ));
    }
    let options = Options::parse(options, Scope::Impl)?;
    if options.open {
        return crate::open::methods(options, item);
    }
    if options.module.is_some()
        || options.name.is_some()
        || options.fields.is_some()
        || options.extends.is_some()
        || options.base.is_some()
        || options.bases.is_some()
        || options.metaclass.is_some()
        || options.firstlineno.is_some()
        || options.doc.is_some()
    {
        return Err(Error::new_spanned(
            &item.self_ty,
            "`module`, `name`, `fields`, `extends`, `base`, `bases`, `metaclass`, `firstlineno` and `doc` describe an open class: add `open`, or name a sealed class on its struct",
        ));
    }
    let languages = options.selected();
    let policy = options.policy.unwrap_or(Policy::Coerce);
    let ty = (*item.self_ty).clone();
    let self_name = match &ty {
        Type::Path(path) => path.path.segments.last().map(|s| s.ident.unraw().to_string()),
        _ => None,
    };
    let mut members = Vec::new();
    for entry in &mut item.items {
        if let ImplItem::Fn(function) = entry {
            members.push(Member::parse(function, &ty, languages, policy)?);
        }
    }
    if let Some(extra) = of(&members, Role::Constructor).nth(1) {
        return Err(Error::new_spanned(
            &extra.function,
            "a class has one constructor",
        ));
    }
    for setter in of(&members, Role::Setter) {
        if !of(&members, Role::Getter).any(|getter| getter.base == setter.base) {
            let message = format!("no `#[getter] fn {}` for this setter", setter.base);
            return Err(Error::new_spanned(&setter.function, message));
        }
    }
    let renames = options.renames();
    let class = |lang: Language, constant: &str, selected: bool| {
        selected.then(|| {
            // The construction entries come first, where `Class::for_payload` expects them.
            let constructor = of(&members, Role::Constructor).next();
            let constructed = constructor.is_some_and(|member| member.names.get(lang).is_some());
            let entries = constructor
                .into_iter()
                .chain(members.iter().filter(|member| member.role != Role::Constructor))
                .filter_map(|member| member.entry(lang, &ty, &members));
            let name = renames.get(lang).map_or_else(
                || quote!(<#ty as ::vm::binding::ClassInfo>::NAME),
                ToTokens::to_token_stream,
            );
            let constant = Ident::new(constant, proc_macro2::Span::call_site());
            let fields_const = match lang {
                Language::Python => quote!(<#ty as ::vm::binding::ClassInfo>::FIELDS_PY),
                Language::JavaScript => quote!(<#ty as ::vm::binding::ClassInfo>::FIELDS_JS),
            };
            let js_properties = (lang == Language::JavaScript).then(|| quote!(.with_js_properties()));
            quote! {
                /// The class of this type in one language; `install` creates it in an
                /// interpreter and returns it.
                pub const #constant: &'static ::vm::binding::Class = {
                    static CLASS: ::vm::binding::Class = ::vm::binding::Class::new(
                        <#ty as ::vm::binding::ClassInfo>::MODULE,
                        #name,
                        <#ty as ::vm::binding::ClassInfo>::DOC,
                        &[#(#entries),*],
                    )
                    .for_payload::<#ty>(#constructed)
                    .with_fields(#fields_const)
                    #js_properties;
                    &CLASS
                };
            }
        })
    };
    let py = class(Language::Python, "PY", languages.0);
    let js = class(Language::JavaScript, "JS", languages.1);

    let into_py = languages.0.then(|| {
        quote! {
            #[automatically_derived]
            impl ::vm::binding::IntoReturn<::vm::binding::Python> for #ty {
                #[inline]
                fn into_return(
                    self,
                    rt: &mut ::vm::binding::Rt,
                ) -> ::vm::binding::PyResult<::vm::binding::Value> {
                    ::vm::binding::class_instance::<Self>(rt, Self::PY, self)
                }
            }
        }
    });
    let into_js = languages.1.then(|| {
        quote! {
            #[automatically_derived]
            impl ::vm::binding::IntoReturn<::vm::binding::JavaScript> for #ty {
                #[inline]
                fn into_return(
                    self,
                    rt: &mut ::vm::binding::Rt,
                ) -> ::vm::binding::PyResult<::vm::binding::Value> {
                    ::vm::binding::class_instance::<Self>(rt, Self::JS, self)
                }
            }
        }
    });

    let py_class_name = if languages.0 {
        let name = renames.py.as_ref().map_or_else(
            || quote!(<#ty as ::vm::binding::ClassInfo>::NAME),
            ToTokens::to_token_stream,
        );
        quote!(::core::option::Option::Some(#name))
    } else {
        quote!(::core::option::Option::None)
    };
    let js_class_name = if languages.1 {
        let name = renames.js.as_ref().map_or_else(
            || quote!(<#ty as ::vm::binding::ClassInfo>::NAME),
            ToTokens::to_token_stream,
        );
        quote!(::core::option::Option::Some(#name))
    } else {
        quote!(::core::option::Option::None)
    };
    let ctor_schema = of(&members, Role::Constructor).next().map_or_else(
        || quote!(::core::option::Option::None),
        |ctor| {
            let s = ctor.fn_schema(self_name.as_deref(), false);
            quote!(::core::option::Option::Some(#s))
        },
    );
    let prop_schemas = of(&members, Role::Getter).map(|getter| {
        let py_name = getter.names.py.as_ref().map_or_else(
            || quote!(::core::option::Option::None),
            |lit| quote!(::core::option::Option::Some(#lit)),
        );
        let js_name = getter.names.js.as_ref().map_or_else(
            || quote!(::core::option::Option::None),
            |lit| quote!(::core::option::Option::Some(#lit)),
        );
        let doc_opt = getter.doc.as_deref().map_or_else(
            || quote!(::core::option::Option::None),
            |d| quote!(::core::option::Option::Some(#d)),
        );
        let prop_ty = schema::return_type_ref(&getter.ret_ty, self_name.as_deref());
        let writable = of(&members, Role::Setter).any(|s| s.base == getter.base);
        let cfg = &getter.cfg;
        quote! {
            #(#cfg)*
            ::vm::binding::PropSchema {
                py_name: #py_name,
                js_name: #js_name,
                doc: #doc_opt,
                ty: #prop_ty,
                writable: #writable,
            }
        }
    });
    let method_schemas = members
        .iter()
        .filter(|m| matches!(m.role, Role::Method | Role::Static | Role::Factory))
        .map(|m| m.fn_schema(self_name.as_deref(), true));

    let export_py = if languages.0 {
        quote!(::core::option::Option::Some(Self::PY))
    } else {
        quote!(::core::option::Option::None)
    };
    let export_js = if languages.1 {
        quote!(::core::option::Option::Some(Self::JS))
    } else {
        quote!(::core::option::Option::None)
    };

    Ok(quote! {
        #item
        impl #ty {
            #py
            #js

            /// Compile-time declaration schema of this native class.
            #[allow(dead_code, reason = "schemas are consumed by exports and declaration generators")]
            pub const SCHEMA: ::vm::binding::ClassSchema = ::vm::binding::ClassSchema {
                module: <#ty as ::vm::binding::ClassInfo>::MODULE,
                py_name: #py_class_name,
                js_name: #js_class_name,
                doc: <#ty as ::vm::binding::ClassInfo>::DOC,
                subclass: <#ty as ::vm::binding::ClassInfo>::SUBCLASS,
                constructor: #ctor_schema,
                properties: &[#(#prop_schemas),*],
                fields: <#ty as ::vm::binding::ClassInfo>::FIELD_LAYOUT,
                methods: &[#(#method_schemas),*],
            };

            /// Combined Python and JavaScript export for `exports![...]`.
            #[allow(dead_code, reason = "callers may use `PY`/`JS` directly or `exports![...]`")]
            pub const EXPORT: ::vm::binding::Export = ::vm::binding::Export::Class {
                py: #export_py,
                js: #export_js,
                schema: ::core::option::Option::Some(&Self::SCHEMA),
            };
        }
        #into_py
        #into_js
    })
}
