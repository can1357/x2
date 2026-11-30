//! `#[native]` on a struct and on its impl block: a Rust type as a guest class.

use proc_macro2::TokenStream;
use quote::{ToTokens, quote};
use syn::ext::IdentExt;
use syn::{
    Attribute, DeriveInput, Error, Ident, ImplItem, ImplItemFn, ItemImpl, ItemStruct, LitStr, Meta,
    Type,
};

use crate::bind::{Params, Returns, Target};
use crate::options::{Exports, Options, Scope, doc};
use crate::{Language, Policy, payload};

/// The struct: its trace, derived from its fields, and the identity of its class.
pub fn payload(options: TokenStream, item: &ItemStruct) -> syn::Result<TokenStream> {
    let options = Options::parse(options, Scope::Struct)?;
    let name = &item.ident;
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
        {
            return fail("`alias`, `hidden`, `enumerable`, `class`, `setup`, `signature`, `attr`, `doc`, `same` and `leaf` belong to open classes");
        }
        if params.this && (!params.receiver || marked.is_some_and(|role| role != Role::Setter)) {
            return fail("in a sealed class, `this: This` follows `&self` in a method or setter: it names the payload's instance");
        }
        let role = match marked {
            Some(Role::Constructor) if params.receiver || !instance => {
                return fail(
                    "a constructor takes no `self` and returns `Self` or `PyResult<Self>`",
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
                let length = self.params.count();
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
}

fn of(members: &[Member], role: Role) -> impl Iterator<Item = &Member> {
    members.iter().filter(move |member| member.role == role)
}

/// The impl block: every function exported, and the classes `Type::PY` and `Type::JS`.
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
                    #js_properties;
                    &CLASS
                };
            }
        })
    };
    let py = class(Language::Python, "PY", languages.0);
    let js = class(Language::JavaScript, "JS", languages.1);
    Ok(quote! {
        #item
        impl #ty {
            #py
            #js
        }
    })
}
