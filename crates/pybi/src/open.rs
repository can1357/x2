//! `#[native(js, open)]` on an impl block: a JavaScript heap class whose members are natives
//! taking the receiver as `this: This` (ADR 0200, `vm::binding::open`). `#[native(py, open)]`
//! is the Python form ([`crate::open_py`]).

use proc_macro2::TokenStream;
use quote::quote;
use syn::ext::IdentExt;
use syn::{Error, ImplItem, ImplItemFn, ItemImpl, LitStr, Type};

use crate::bind::{Params, Receiver, Returns, Target};
use crate::class::{Role, take};
use crate::options::Options;
use crate::{Language, Policy};

/// One exported function of the block.
struct Member {
    role: Role,
    function: syn::Ident,
    /// The property: the getter's for a setter (`set_x` writes `x`).
    base: String,
    /// The JS key: camelCase, renamed, or `[Symbol.name]`.
    key: LitStr,
    aliases: Vec<LitStr>,
    hidden: bool,
    enumerable: bool,
    /// Defined on the constructor: no `this`, or `#[native(class)]`.
    on_class: bool,
    params: Params,
    policy: Policy,
    /// `leaf(...)`: the effects the body declares besides its binder's.
    leaf: Option<Vec<syn::Ident>>,
    cfg: Vec<syn::Attribute>,
}

impl Member {
    fn parse(function: &ImplItemFn, ty: &Type, options: Options, role: Option<Role>, policy: Policy) -> syn::Result<Self> {
        let sig = &function.sig;
        let fail = |message: &str| Err(Error::new_spanned(sig, message));
        let params = Params::parse(sig, true)?;
        if params.receiver {
            return fail("an open class has no payload: take `this: This`, not `&self`");
        }
        if !matches!(Returns::parse(&sig.output, Some(ty)), Returns::Value) {
            return fail("an open class has no payload to return: return `This` or a value");
        }
        if options.renames().py.is_some() || options.selected() == (true, false) {
            return fail("a JavaScript open class's members are JavaScript only");
        }
        if options.signature.is_some() || options.attr || options.doc.is_some() || options.same.is_some() {
            return fail("`signature`, `attr`, `doc` and `same` belong to Python open classes");
        }
        if options.leaf.is_some() && role == Some(Role::Constructor) {
            return fail("a constructor initializes `this`: it is no leaf");
        }
        if options.leaf.is_some() && (params.count() != 0 || params.variadic()) {
            return fail("a leaf runs no guest code: it takes no positional arguments, whose conversion could");
        }
        let role = match role {
            Some(Role::Constructor) if !params.this => {
                return fail("an open class's constructor initializes `this: This`");
            }
            Some(Role::Getter) if params.count() != 0 => {
                return fail("a getter takes no fixed positional arguments");
            }
            Some(Role::Setter) if params.count() != 1 || params.variadic() => {
                return fail("a setter takes the new value");
            }
            Some(role) => role,
            None if params.this => Role::Method,
            None => Role::Static,
        };
        let rust = sig.ident.unraw().to_string();
        let base = match role {
            Role::Setter => match rust.strip_prefix("set_") {
                Some(property) if !property.is_empty() => property.to_owned(),
                _ => return fail("name a setter `set_<property>`, after the getter `<property>`"),
            },
            _ => rust,
        };
        let names = options.names(&base, sig.ident.span(), Some((false, true)))?;
        let key = names.js.expect("an open class exports to JavaScript");
        if role == Role::Setter && options.renames().js.is_some() {
            return fail("a setter follows its getter's name: rename the getter");
        }
        if !options.aliases.is_empty() && !matches!(role, Role::Method | Role::Static) {
            return fail("only a method has aliases");
        }
        Ok(Self {
            role,
            function: sig.ident.clone(),
            base,
            key,
            aliases: options.aliases,
            hidden: options.hidden,
            enumerable: options.enumerable,
            on_class: options.class || !params.this,
            params,
            policy: options.policy.unwrap_or(policy),
            leaf: options.leaf,
            cfg: function.attrs.iter().filter(|attr| attr.path().is_ident("cfg")).cloned().collect(),
        })
    }

    /// The `NativeFn` of this member: the receiver comes first when it takes `this`.
    fn entry(&self, ty: &Type, source: Receiver) -> TokenStream {
        let target = Target::Associated { ty, name: &self.function };
        let source = if self.params.this { source } else { Receiver::Window };
        self.params.entry_from(Language::JavaScript, target, self.policy, Returns::Value, source)
    }

    /// The `MethodDef` of a function member named `name`.
    fn def(&self, ty: &Type, name: &str) -> TokenStream {
        let entry = self.entry(ty, Receiver::FirstArgument);
        let length = self.params.required();
        let receiver = self.params.this.then(|| quote!(.with_js_receiver()));
        let leaf = self.leaf.as_deref().map(crate::open_py::as_leaf);
        quote!(&::vm::binding::MethodDef::method(#name, #entry).with_js_length(#length) #receiver #leaf)
    }
}

/// The impl block of an open class: every function a member, and the class `Type::JS`.
pub fn methods(options: Options, mut item: ItemImpl) -> syn::Result<TokenStream> {
    if options.selected() == (true, false) {
        return crate::open_py::methods(options, item);
    }
    if options.selected() != (false, true) {
        return Err(Error::new_spanned(
            &item.self_ty,
            "an open class is built for one language: name `py` or `js`",
        ));
    }
    if options.renames().js.is_some() {
        return Err(Error::new_spanned(&item.self_ty, "name an open class with `name = \"...\"`"));
    }
    if options.bases.is_some() || options.metaclass.is_some() || options.firstlineno.is_some() || options.doc.is_some() {
        return Err(Error::new_spanned(
            &item.self_ty,
            "`bases`, `metaclass`, `firstlineno` and `doc` describe a Python open class: JavaScript takes `extends` or `base`",
        ));
    }
    let ty = (*item.self_ty).clone();
    let policy = options.policy.unwrap_or(Policy::Coerce);
    let mut members = Vec::new();
    let mut setup = None;
    for entry in &mut item.items {
        let ImplItem::Fn(function) = entry else { continue };
        let (role, member) = take(&mut function.attrs)?;
        if member.setup {
            if role.is_some() || setup.is_some() {
                return Err(Error::new_spanned(&function.sig, "one `#[native(setup)]` function, with no role"));
            }
            setup = Some(function.sig.ident.clone());
            continue;
        }
        members.push(Member::parse(function, &ty, member, role, policy)?);
    }
    let constructors: Vec<_> = members.iter().filter(|member| member.role == Role::Constructor).collect();
    if let Some(extra) = constructors.get(1) {
        return Err(Error::new_spanned(&extra.function, "a class has one constructor"));
    }
    let init = constructors.first().map_or_else(
        || quote!(::core::option::Option::None),
        |constructor| {
            let entry = constructor.entry(&ty, Receiver::Initializer);
            let length = constructor.params.required();
            quote! {
                ::core::option::Option::Some(
                    &::vm::binding::MethodDef::method("__init__", #entry)
                        .with_js_es5_init()
                        .with_js_length(#length)
                )
            }
        },
    );
    let mut prototype = Vec::new();
    let mut statics = Vec::new();
    for member in &members {
        let key = &member.key;
        let cfg = &member.cfg;
        let defined = match member.role {
            Role::Constructor | Role::Setter | Role::Factory => continue,
            Role::Method | Role::Static => {
                let def = member.def(&ty, &key.value());
                let aliases = &member.aliases;
                let enumerable = !member.hidden;
                quote! {
                    #(#cfg)*
                    ::vm::binding::Member {
                        key: #key,
                        aliases: &[#(#aliases),*],
                        kind: ::vm::binding::MemberKind::Method { def: #def, enumerable: #enumerable },
                    }
                }
            }
            Role::Getter => {
                let get = member.def(&ty, &format!("get {}", key.value()));
                let set = members
                    .iter()
                    .find(|setter| setter.role == Role::Setter && setter.base == member.base)
                    .map_or_else(
                        || quote!(::core::option::Option::None),
                        |setter| {
                            let def = setter.def(&ty, &format!("set {}", key.value()));
                            quote!(::core::option::Option::Some(#def))
                        },
                    );
                let enumerable = member.enumerable;
                quote! {
                    #(#cfg)*
                    ::vm::binding::Member {
                        key: #key,
                        aliases: &[],
                        kind: ::vm::binding::MemberKind::Accessor {
                            get: ::core::option::Option::Some(#get),
                            set: #set,
                            enumerable: #enumerable,
                        },
                    }
                }
            }
        };
        if member.on_class {
            statics.push(defined);
        } else {
            prototype.push(defined);
        }
    }
    for setter in members.iter().filter(|member| member.role == Role::Setter) {
        let paired = members
            .iter()
            .any(|getter| getter.role == Role::Getter && getter.base == setter.base && getter.on_class == setter.on_class);
        if !paired {
            let message = format!("no `#[getter] fn {}` for this setter", setter.base);
            return Err(Error::new_spanned(&setter.function, message));
        }
    }
    let module = options.module.ok_or_else(|| {
        Error::new_spanned(&item.self_ty, "an open class needs `module = \"...\"`")
    })?;
    let name = options.name.map_or_else(
        || {
            let last = match &ty {
                Type::Path(path) => path.path.segments.last().map(|segment| segment.ident.unraw().to_string()),
                _ => None,
            };
            last.map(|text| LitStr::new(&text, proc_macro2::Span::call_site()))
                .ok_or_else(|| Error::new_spanned(&ty, "name the class with `name = \"...\"`"))
        },
        Ok,
    )?;
    let base = match (&options.extends, &options.base) {
        (Some(class), _) => quote!(::core::option::Option::Some(::vm::binding::Base::Class(<#class>::JS))),
        (_, Some(resolve)) => quote!(::core::option::Option::Some(::vm::binding::Base::Resolve(#resolve))),
        _ => quote!(::core::option::Option::None),
    };
    let fields = options.fields.unwrap_or_default();
    let setup = setup.map_or_else(
        || quote!(::core::option::Option::None),
        |function| quote!(::core::option::Option::Some(<#ty>::#function)),
    );
    Ok(quote! {
        #item
        impl #ty {
            /// The JavaScript class; `install` creates it in an interpreter and returns it.
            pub const JS: &'static ::vm::binding::OpenClass = {
                static CLASS: ::vm::binding::OpenClass = ::vm::binding::OpenClass::new(
                    #module,
                    #name,
                    #base,
                    &[#(#fields),*],
                    #init,
                    &[#(#prototype),*],
                    &[#(#statics),*],
                    #setup,
                );
                &CLASS
            };

            /// Combined export entry for `exports![...]`.
            #[allow(dead_code, reason = "callers may use `JS` directly or `exports![...]`")]
            pub const EXPORT: ::vm::binding::Export = ::vm::binding::Export::Open(Self::JS);
        }
    })
}
