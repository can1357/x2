//! Attribute arguments, export selection and guest-facing names.

use proc_macro2::{Span, TokenStream};
use syn::parse::Parser;
use syn::{Attribute, Error, Expr, ExprArray, ExprLit, Lit, LitStr, Meta, Path, Token};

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
            Self::Function => "expected `py`, `js`, `pure`, `coerce` or `validate`",
            Self::Struct => "expected `module = \"...\"`, `name = \"...\"` or `subclass`",
            Self::Impl => {
                "expected `py`, `js`, `coerce`, `validate`, or for an open class `open`, `module`, `name`, `fields`, `extends` or `base`"
            }
            Self::Member => {
                "expected `py`, `js`, `coerce`, `validate`, or in an open class `alias`, `hidden`, `enumerable`, `class` or `setup`"
            }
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
    /// `class`: a member of the constructor even though it takes `this` (`EventEmitter.init`).
    pub class: bool,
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
                "subclass" => class,
                "module" | "name" => class || scope == Scope::Impl,
                "open" | "fields" | "extends" | "base" => scope == Scope::Impl,
                "alias" | "hidden" | "enumerable" | "setup" | "class" => scope == Scope::Member,
                _ => false,
            };
            if !known {
                return Err(meta.error(scope.expected()));
            }
            let duplicate = match key.as_str() {
                "py" => options.named.0,
                "js" => options.named.1,
                "pure" => options.pure,
                "subclass" => options.subclass,
                "module" => options.module.is_some(),
                "name" => options.name.is_some(),
                "open" => options.open,
                "fields" => options.fields.is_some(),
                "extends" | "base" => options.extends.is_some() || options.base.is_some(),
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
fn camel(name: &str) -> String {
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
