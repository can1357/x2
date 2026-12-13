//! Attribute arguments, export selection and guest-facing names.

use proc_macro2::{Span, TokenStream};
use syn::parse::{Parse, ParseStream, Parser};
use syn::{Attribute, Error, Expr, ExprArray, ExprLit, ExprPath, Ident, Lit, LitInt, LitStr, Meta, Path, Token};

use crate::{Language, Policy};

/// Where an attribute appears, which decides the arguments it accepts.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Function,
    Struct,
    Impl,
    Member,
}

impl Scope {
    const fn expected(self) -> &'static str {
        match self {
            Self::Function => "expected `py`, `js`, `pure`, `reads`, `leaf`, `frames`, `coerce` or `validate`",
            Self::Struct => "expected `module = \"...\"`, `name = \"...\"` or `subclass`",
            Self::Impl => {
                "expected `py`, `js`, `coerce`, `validate`, or for an open class `open`, `module`, `name`, `fields`, `extends`, `base`, `bases`, `metaclass`, `firstlineno` or `doc`"
            }
            Self::Member => {
                "expected `py`, `js`, `coerce`, `validate`, `reads`, `frames`, or in an open class `alias`, `hidden`, `enumerable`, `class`, `setup`, `signature`, `attr`, `doc`, `same` or `leaf`"
            }
        }
    }
}

/// A base or the metaclass of a Python open class.
pub enum ClassRef {
    /// A Rust type with a `PY` class (an open class or a payload class).
    Type(Path),
    /// `"module.Name"` or `"package.module:Outer.Inner"`: imported when the class is built.
    Import(LitStr),
}

impl ClassRef {
    fn parse(expr: &Expr) -> syn::Result<Self> {
        match expr {
            Expr::Lit(ExprLit { lit: Lit::Str(text), .. }) => Ok(Self::Import(text.clone())),
            Expr::Path(ExprPath { path, qself: None, .. }) => Ok(Self::Type(path.clone())),
            other => Err(Error::new_spanned(
                other,
                "expected a type with an open or payload Python class, or \"module.Name\"",
            )),
        }
    }
}

/// The arguments of one `#[native(...)]`.
#[derive(Default)]
pub struct Options {
    /// Whether the attribute names `py` and `js`.
    named: (bool, bool),
    /// `py = "..."`.
    py_name: Option<LitStr>,
    /// `js = "..."`.
    js_name: Option<LitStr>,
    pub pure: bool,
    /// `reads`: reads state without allocating, raising, writing or calling back.
    pub reads: bool,
    /// `frames`: inspects caller frames, so never emits a typed `NativeSig`.
    pub frames: bool,
    /// `subclass`: guests can subclass the class, whose payload then lives outside the
    /// instance.
    pub subclass: bool,
    pub policy: Option<Policy>,
    pub module: Option<LitStr>,
    pub name: Option<LitStr>,
    /// `open`: a JS heap class without a payload (ADR 0200).
    pub open: bool,
    /// `fields = ["_events", ...]`: the own properties an open class's initializer creates.
    pub fields: Option<Vec<LitStr>>,
    /// `extends = Type`: the open class an open class extends.
    pub extends: Option<Path>,
    /// `base = path`: a function producing the base class at install.
    pub base: Option<Path>,
    /// `alias = "on"`, repeatable: more keys for the same function.
    pub aliases: Vec<LitStr>,
    /// `hidden`: a non-enumerable method.
    pub hidden: bool,
    /// `enumerable`: an enumerable accessor.
    pub enumerable: bool,
    /// `setup`: the open class's setup function, not a member.
    pub setup: bool,
    /// `class`: a member of the constructor even though it takes `this` (`EventEmitter.init`);
    /// in a Python open class, a `classmethod`.
    pub class: bool,
    /// `bases = [Type, "module.Name"]`: a Python open class's bases.
    pub bases: Option<Vec<ClassRef>>,
    /// `metaclass = Type` or `"module.Name"`: a Python open class's explicit metaclass.
    pub metaclass: Option<ClassRef>,
    /// `firstlineno = N`: the line of the upstream class statement (`__firstlineno__`).
    pub firstlineno: Option<LitInt>,
    /// `signature = "(self, a, b=1, *, c)"`: a Python open class member's upstream
    /// signature.
    pub signature: Option<LitStr>,
    /// `attr`: a Python open class member that is a data attribute, the function's result.
    pub attr: bool,
    /// `doc = "..."`: a Python open class's or member's `__doc__`, verbatim (the upstream
    /// docstring after the compiler's dedent, leading and trailing newlines included), in
    /// place of the doc comment, which then documents the Rust item only.
    pub doc: Option<LitStr>,
    /// `same = "__and__"`: a Python open class member binding, at its own position, the
    /// namespace entry an earlier member made (`__rand__ = __and__` later in a class body).
    pub same: Option<LitStr>,
    /// `leaf` or `leaf(reads, writes, allocates, throws)`: an open class member whose body
    /// runs no guest code, inspects no frame and keeps the GIL, with those effects besides
    /// its binder's (`MethodDef::as_leaf`).
    pub leaf: Option<Vec<Ident>>,
}

/// One value per selected language.
pub struct Exports<T> {
    pub py: Option<T>,
    pub js: Option<T>,
}

impl<T> Exports<T> {
    pub const fn get(&self, lang: Language) -> Option<&T> {
        match lang {
            Language::Python => self.py.as_ref(),
            Language::JavaScript => self.js.as_ref(),
        }
    }
}

impl Options {
    pub fn parse(tokens: TokenStream, scope: Scope) -> syn::Result<Self> {
        let mut options = Self::default();
        syn::meta::parser(|meta| {
            let key = meta.path.get_ident().map_or_default(ToString::to_string);
            let class = scope == Scope::Struct;
            let known = match key.as_str() {
                "py" | "js" | "validate" | "coerce" => !class,
                "pure" => scope == Scope::Function,
                "reads" | "frames" => matches!(scope, Scope::Function | Scope::Member),
                "leaf" => matches!(scope, Scope::Function | Scope::Member),
                "subclass" => class,
                "module" | "name" => class || scope == Scope::Impl,
                "open" | "fields" | "extends" | "base" | "bases" | "metaclass" | "firstlineno" => {
                    scope == Scope::Impl
                }
                "alias" | "hidden" | "enumerable" | "setup" | "class" | "signature" | "attr" => {
                    scope == Scope::Member
                }
                "doc" => matches!(scope, Scope::Impl | Scope::Member),
                "same" => scope == Scope::Member,
                _ => false,
            };
            if !known {
                return Err(meta.error(scope.expected()));
            }
            let duplicate = match key.as_str() {
                "py" => options.named.0,
                "js" => options.named.1,
                "pure" => options.pure,
                "reads" => options.reads,
                "frames" => options.frames,
                "subclass" => options.subclass,
                "module" => options.module.is_some(),
                "name" => options.name.is_some(),
                "open" => options.open,
                "fields" => options.fields.is_some(),
                "extends" | "base" => options.extends.is_some() || options.base.is_some(),
                "bases" => options.bases.is_some(),
                "metaclass" => options.metaclass.is_some(),
                "firstlineno" => options.firstlineno.is_some(),
                "signature" => options.signature.is_some(),
                "attr" => options.attr,
                "doc" => options.doc.is_some(),
                "same" => options.same.is_some(),
                "leaf" => options.leaf.is_some(),
                "alias" => false,
                "hidden" => options.hidden,
                "enumerable" => options.enumerable,
                "setup" => options.setup,
                "class" => options.class,
                _ => options.policy.is_some(),
            };
            if duplicate {
                return Err(meta.error("given more than once"));
            }
            match key.as_str() {
                "py" | "js" => {
                    let rename = meta
                        .input
                        .peek(Token![=])
                        .then(|| meta.value()?.parse())
                        .transpose()?;
                    let (named, name) = if key == "py" {
                        (&mut options.named.0, &mut options.py_name)
                    } else {
                        (&mut options.named.1, &mut options.js_name)
                    };
                    (*named, *name) = (true, rename);
                }
                "pure" => options.pure = true,
                "reads" => options.reads = true,
                "frames" => options.frames = true,
                "subclass" => options.subclass = true,
                "module" => options.module = Some(meta.value()?.parse()?),
                "name" => options.name = Some(meta.value()?.parse()?),
                "open" => options.open = true,
                "fields" => {
                    let list: ExprArray = meta.value()?.parse()?;
                    let names = list
                        .elems
                        .iter()
                        .map(|element| match element {
                            Expr::Lit(ExprLit {
                                lit: Lit::Str(text),
                                ..
                            }) => Ok(text.clone()),
                            other => Err(Error::new_spanned(other, "expected a string literal")),
                        })
                        .collect::<syn::Result<_>>()?;
                    options.fields = Some(names);
                }
                "extends" => options.extends = Some(meta.value()?.parse()?),
                "base" => options.base = Some(meta.value()?.parse()?),
                "bases" => {
                    let list: ExprArray = meta.value()?.parse()?;
                    options.bases = Some(list.elems.iter().map(ClassRef::parse).collect::<syn::Result<_>>()?);
                }
                "metaclass" => {
                    let expr: Expr = meta.value()?.parse()?;
                    options.metaclass = Some(ClassRef::parse(&expr)?);
                }
                "firstlineno" => options.firstlineno = Some(meta.value()?.parse()?),
                "signature" => options.signature = Some(meta.value()?.parse()?),
                "doc" => options.doc = Some(meta.value()?.parse()?),
                "same" => options.same = Some(meta.value()?.parse()?),
                "leaf" => {
                    let mut effects = Vec::new();
                    if meta.input.peek(syn::token::Paren) {
                        meta.parse_nested_meta(|effect| {
                            let Some(name) = effect.path.get_ident() else {
                                return Err(effect.error("expected `reads`, `writes`, `allocates` or `throws`"));
                            };
                            if !matches!(name.to_string().as_str(), "reads" | "writes" | "allocates" | "throws") {
                                return Err(effect.error("expected `reads`, `writes`, `allocates` or `throws`"));
                            }
                            effects.push(name.clone());
                            Ok(())
                        })?;
                    }
                    options.leaf = Some(effects);
                }
                "attr" => options.attr = true,
                "alias" => options.aliases.push(meta.value()?.parse()?),
                "hidden" => options.hidden = true,
                "enumerable" => options.enumerable = true,
                "setup" => options.setup = true,
                "class" => options.class = true,
                "validate" => options.policy = Some(Policy::Validate),
                _ => options.policy = Some(Policy::Coerce),
            }
            Ok(())
        })
        .parse2(tokens)?;
        Ok(options)
    }

    /// Whether Python and JavaScript are selected: both, unless the attribute names one.
    pub const fn selected(&self) -> (bool, bool) {
        let (py, js) = self.named;
        let all = !py && !js;
        (all || py, all || js)
    }

    /// The explicit `py = "..."` and `js = "..."` names.
    pub fn renames(&self) -> Exports<LitStr> {
        Exports {
            py: self.py_name.clone(),
            js: self.js_name.clone(),
        }
    }

    /// The export names of the item `base`: its Rust name in Python and the camelCase form
    /// in JavaScript, unless renamed. A member of a class (`within`) follows the class's
    /// languages and may narrow them.
    pub fn names(
        &self,
        base: &str,
        span: Span,
        within: Option<(bool, bool)>,
    ) -> syn::Result<Exports<LitStr>> {
        let named = self.named.0 || self.named.1;
        let (py, js) = match within {
            Some(class) if !named => class,
            Some((class_py, class_js)) => {
                let (py, js) = self.selected();
                if (py && !class_py) || (js && !class_js) {
                    return Err(Error::new(
                        span,
                        "the class is not exported to that language",
                    ));
                }
                (py, js)
            }
            None => self.selected(),
        };
        let renames = self.renames();
        Ok(Exports {
            py: py.then(|| renames.py.unwrap_or_else(|| LitStr::new(base, span))),
            js: js.then(|| {
                renames
                    .js
                    .unwrap_or_else(|| LitStr::new(&camel(base), span))
            }),
        })
    }
}

/// `listener_count` as `listenerCount`. Leading underscores and dunder names are kept.
pub(crate) fn camel(name: &str) -> String {
    if name.starts_with("__") && name.ends_with("__") {
        return name.to_owned();
    }
    let body = name.trim_start_matches('_');
    let mut out = name[..name.len() - body.len()].to_owned();
    for (index, word) in body.split('_').filter(|word| !word.is_empty()).enumerate() {
        let mut chars = word.chars();
        match chars.next() {
            Some(first) if index > 0 => out.extend(first.to_uppercase().chain(chars)),
            _ => out.push_str(word),
        }
    }
    out
}

/// The text of an item's doc comment, as rustdoc joins it.
pub fn doc(attrs: &[Attribute]) -> Option<String> {
    let mut lines = Vec::new();
    for attr in attrs {
        if attr.path().is_ident("doc")
            && let Meta::NameValue(meta) = &attr.meta
            && let Expr::Lit(ExprLit {
                lit: Lit::Str(text),
                ..
            }) = &meta.value
        {
            let line = text.value();
            lines.push(line.strip_prefix(' ').unwrap_or(&line).to_owned());
        }
    }
    let text = lines.join("\n");
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// One bit-flag accessor inside `#[native(flags(...))]`.
pub struct FlagSpec {
    pub doc: Option<String>,
    pub name: Ident,
    pub mask: Expr,
}

impl Parse for FlagSpec {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let attrs = input.call(Attribute::parse_outer)?;
        let name: Ident = input.parse()?;
        let _: Token![=] = input.parse()?;
        let mask: Expr = input.parse()?;
        Ok(Self {
            doc: doc(&attrs),
            name,
            mask,
        })
    }
}

/// Parsed field-level `#[native(...)]` declaration on a payload struct field (E7).
#[derive(Default)]
pub struct FieldOptions {
    pub get: bool,
    pub set: bool,
    pub py_name: Option<LitStr>,
    pub js_name: Option<LitStr>,
    pub policy: Option<Policy>,
    pub flags: Option<Vec<FlagSpec>>,
}

impl FieldOptions {
    pub fn parse(tokens: TokenStream) -> syn::Result<Self> {
        let mut options = Self::default();
        let parser = |input: ParseStream<'_>| {
            while !input.is_empty() {
                let ident: Ident = input.parse()?;
                match ident.to_string().as_str() {
                    "get" => options.get = true,
                    "set" => options.set = true,
                    "coerce" => options.policy = Some(Policy::Coerce),
                    "validate" => options.policy = Some(Policy::Validate),
                    "py" => {
                        let _: Token![=] = input.parse()?;
                        options.py_name = Some(input.parse()?);
                    }
                    "js" => {
                        let _: Token![=] = input.parse()?;
                        options.js_name = Some(input.parse()?);
                    }
                    "flags" => {
                        let content;
                        syn::parenthesized!(content in input);
                        let list = content.parse_terminated(FlagSpec::parse, Token![,])?;
                        options.flags = Some(list.into_iter().collect());
                    }
                    _ => {
                        return Err(Error::new_spanned(
                            ident,
                            "expected `get`, `set`, `flags(...)`, `py = \"...\"`, `js = \"...\"`, `coerce` or `validate`",
                        ));
                    }
                }
                if !input.is_empty() {
                    let _: Token![,] = input.parse()?;
                }
            }
            Ok(())
        };
        parser.parse2(tokens)?;
        Ok(options)
    }
}

#[cfg(test)]
mod tests {
    use super::camel;

    #[test]
    fn camel_case_keeps_underscore_prefixes_and_dunders() {
        for (rust, js) in [
            ("on", "on"),
            ("listener_count", "listenerCount"),
            ("set_max_listeners", "setMaxListeners"),
            ("_private_field", "_privateField"),
            ("type_", "type"),
            ("__len__", "__len__"),
            ("a__b", "aB"),
        ] {
            assert_eq!(camel(rust), js);
        }
    }
}
