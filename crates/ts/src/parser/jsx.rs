//! JSX elements, parsed from the lexer's JSX tokens ([`crate::lexer::lex_jsx`]) and lowered
//! on the spot to the calls Bun 1.4.4's runtime transpiler emits (`visit_expr.rs`
//! `e_jsx_element`), so scope analysis and code generation see ordinary expressions.
//!
//! - **Tag.** A name with `-` or `:`, or a lowercase name without `.`, is a string
//!   (`"div"`, `"my-el"`, `"svg:rect"`); otherwise a reference or member chain (`Foo`,
//!   `this.X`, `ui.Button`). A fragment `<>` is the runtime's `Fragment`.
//! - **Props.** `name="text"`, `name={expr}`, `name` (`true`), `{...spread}`, and Bun's
//!   shorthands `{name}`, `{a.name}`, `{"name"}`; a `key` without a value is dropped.
//! - **Classic runtime**: `factory(type, props | null, ...children)`.
//! - **Automatic runtime**: `children` joins the props (an array when there are several
//!   or one spread: "static" children), `key` moves out of them, and the call is
//!   `jsxDEV(type, props, key, isStatic, undefined, this)` in development, else
//!   `jsxs(type, props[, key])` for static children and `jsx(type, props[, key])`. A
//!   lone `{...object literal}` prop stands for its properties. A `key` after a spread
//!   falls back to `createElement(type, props, ...children)` from the import source.
//!
//! The automatic runtime's functions are imported at the top of the module under names
//! starting with `.`, which no identifier can spell. Synthesized names and imports get
//! spans past the end of the source, since scope analysis keys references by their
//! `span.start`.

use std::collections::HashMap;

use super::expr::ident_expr;
use super::{BumpVec, PResult, ParseArena, Parser, node};
use crate::ast::{
    ArrayElem, CallArg, Expr, ImportDecl, ImportSpecifier, MemberProp, ObjectProp, PropKey, Stmt,
};
use crate::token::{Literal, Span, TokenKind};
use crate::{CompileError, JsxOptions, JsxRuntime};

/// A function the automatic runtime imports.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Import {
    Jsx,
    Jsxs,
    JsxDev,
    Fragment,
    CreateElement,
}

impl Import {
    /// Every import, in the order Bun lists them.
    const ALL: [Self; 5] = [Self::Jsx, Self::Jsxs, Self::JsxDev, Self::Fragment, Self::CreateElement];

    /// The export name.
    const fn name(self) -> &'static str {
        match self {
            Self::Jsx => "jsx",
            Self::Jsxs => "jsxs",
            Self::JsxDev => "jsxDEV",
            Self::Fragment => "Fragment",
            Self::CreateElement => "createElement",
        }
    }

    /// The hidden local binding.
    const fn local(self) -> &'static str {
        match self {
            Self::Jsx => ".jsx",
            Self::Jsxs => ".jsxs",
            Self::JsxDev => ".jsxDEV",
            Self::Fragment => ".Fragment",
            Self::CreateElement => ".createElement",
        }
    }
}

/// The parser's JSX state in a JSX file.
pub(super) struct JsxState<'a> {
    arena: &'a ParseArena,
    /// The options, with the file's pragmas applied.
    options: JsxOptions,
    /// The lexer's [`crate::lexer::Lexed::jsx_failures`].
    failures: HashMap<u32, CompileError>,
    pub(super) parsed_element: bool,
    /// Which of [`Import::ALL`] some element used.
    used: [bool; Import::ALL.len()],
    /// The next unused synthetic `span.start` (past the end of the source).
    next_span: u32,
}

impl<'a> JsxState<'a> {
    /// The state for a file with `options` (pragmas applied) whose source is
    /// `source_len` bytes long.
    pub(super) const fn new(
        arena: &'a ParseArena,
        options: JsxOptions,
        failures: HashMap<u32, CompileError>,
        source_len: u32,
    ) -> Self {
        Self {
            arena,
            options,
            failures,
            parsed_element: false,
            used: [false; Import::ALL.len()],
            next_span: source_len.saturating_add(1),
        }
    }

    /// A span no source node has, at the line and column of `at`.
    const fn synthetic_span(&mut self, at: Span) -> Span {
        let start = self.next_span;
        self.next_span = start.saturating_add(1);
        Span::new(start, start, at.line, at.col)
    }

    /// The reference to `import`, recording its use.
    const fn import(&mut self, import: Import, at: Span) -> Expr<'a> {
        self.used[import as usize] = true;
        Expr::Ident(import.local(), self.synthetic_span(at))
    }

    /// The classic runtime's factory (`fragment` false) or fragment, at a fresh span.
    fn classic(&mut self, fragment: bool, at: Span) -> Expr<'a> {
        let span = self.synthetic_span(at);
        let parts = if fragment {
            &self.options.fragment
        } else {
            &self.options.factory
        };
        member_expr(self.arena, parts, span)
    }

    /// The call `element` compiles to.
    fn lower(&mut self, element: Element<'a>) -> Expr<'a> {
        let Element {
            tag,
            mut props,
            key,
            first_spread,
            mut children,
            span,
        } = element;
        let runtime = self.options.runtime;
        let development = self.options.development;
        let tag = match tag {
            Some(tag) => tag,
            None if runtime == JsxRuntime::Classic => self.classic(true, span),
            None => self.import(Import::Fragment, span),
        };
        let key_after_spread = matches!((key, first_spread), (Some(key), Some(spread)) if key > spread);
        if runtime == JsxRuntime::Classic || key_after_spread {
            let callee = if runtime == JsxRuntime::Classic {
                self.classic(false, span)
            } else {
                self.import(Import::CreateElement, span)
            };
            let props = if props.is_empty() {
                Expr::Null(span)
            } else {
                Expr::Object(props.into_bump_slice(), span)
            };
            let mut args = BumpVec::with_capacity_in(2 + children.len(), self.arena);
            args.push(CallArg::Expr(tag));
            args.push(CallArg::Expr(props));
            args.append(&mut children);
            return Expr::Call {
                callee: node(self.arena, callee),
                args: args.into_bump_slice(),
                optional: false,
                span,
            };
        }
        let key = key.and_then(|index| match props.remove(index) {
            ObjectProp::KeyValue { value, .. } => Some(value),
            _ => None,
        });
        if key.is_some() {
            props.retain(|prop| {
                !matches!(
                    prop,
                    ObjectProp::KeyValue {
                        key: PropKey::Str("key"),
                        ..
                    }
                )
            });
        }
        // `{...{a: 1}}` alone passes the literal's properties.
        while matches!(props.as_slice(), [ObjectProp::Spread(Expr::Object(..), _)]) {
            if let Some(ObjectProp::Spread(Expr::Object(inner, _), _)) = props.pop() {
                props.clear();
                props.extend_from_slice(inner);
            }
        }
        let is_static = children.len() > 1 || matches!(children.as_slice(), [CallArg::Spread(_)]);
        if is_static {
            let mut items = BumpVec::with_capacity_in(children.len(), self.arena);
            items.extend(children.into_iter().map(array_elem));
            props.push(ObjectProp::KeyValue {
                key: PropKey::Str("children"),
                value: Expr::Array(items.into_bump_slice(), span),
                span,
            });
        } else if let Some(CallArg::Expr(child)) = children.pop() {
            props.push(ObjectProp::KeyValue {
                key: PropKey::Str("children"),
                value: child,
                span,
            });
        }
        let callee = self.import(
            if development {
                Import::JsxDev
            } else if is_static {
                Import::Jsxs
            } else {
                Import::Jsx
            },
            span,
        );
        let mut args = BumpVec::new_in(self.arena);
        args.push(CallArg::Expr(tag));
        args.push(CallArg::Expr(Expr::Object(props.into_bump_slice(), span)));
        match key {
            Some(key) => args.push(CallArg::Expr(key)),
            None if development => args.push(CallArg::Expr(Expr::Undefined(span))),
            None => {}
        }
        if development {
            args.push(CallArg::Expr(Expr::Bool(is_static, span)));
            args.push(CallArg::Expr(Expr::Undefined(span)));
            args.push(CallArg::Expr(Expr::This(span)));
        }
        Expr::Call {
            callee: node(self.arena, callee),
            args: args.into_bump_slice(),
            optional: false,
            span,
        }
    }

    /// The automatic runtime's imports of what the file's elements used: `jsx`, `jsxs`,
    /// `jsxDEV` and `Fragment` from `<source>/jsx-runtime` (`/jsx-dev-runtime` in
    /// development), then `createElement` from the import source.
    pub(super) fn imports(&self) -> BumpVec<'a, Stmt<'a>> {
        let used = |import: Import| self.used[import as usize];
        let named = |imports: &[Import]| -> &'a [ImportSpecifier<'a>] {
            let mut names = BumpVec::new_in(self.arena);
            names.extend(imports.iter().filter(|&&import| used(import)).map(|import| ImportSpecifier::Named {
                imported: import.name(),
                local: import.local(),
            }));
            names.into_bump_slice()
        };
        let source = &self.options.import_source;
        let runtime = if self.options.development {
            "jsx-dev-runtime"
        } else {
            "jsx-runtime"
        };
        let groups = [
            (
                named(&[Import::Jsx, Import::Jsxs, Import::JsxDev, Import::Fragment]),
                format!("{source}/{runtime}"),
            ),
            (named(&[Import::CreateElement]), source.to_string()),
        ];
        let mut start = self.next_span;
        let mut stmts = BumpVec::new_in(self.arena);
        for (specifiers, source) in groups {
            if specifiers.is_empty() {
                continue;
            }
            stmts.push(Stmt::Import(ImportDecl {
                specifiers,
                source: self.arena.alloc_str(&source),
                with_type: None,
                span: Span::new(start, start, 1, 1),
            }));
            start = start.saturating_add(1);
        }
        stmts
    }
}

/// A reference to the `.`-separated `parts` of a factory or fragment, all at `span`.
fn member_expr<'a>(arena: &'a ParseArena, parts: &[Box<str>], span: Span) -> Expr<'a> {
    let (root, members) = parts
        .split_first()
        .map_or(("React", &[][..]), |(root, rest)| (&**root, rest));
    let mut expr = if root == "this" {
        Expr::This(span)
    } else {
        ident_expr(arena.alloc_str(root), span)
    };
    for member in members {
        expr = Expr::Member {
            object: node(arena, expr),
            prop: MemberProp::Ident(arena.alloc_str(member)),
            optional: false,
            span,
        };
    }
    expr
}

/// The prop name Bun's `{expr}` shorthand gives `expr`: a name's, a member's, or a string
/// index's (`{a["b"]}`).
fn shorthand_key<'a>(arena: &'a ParseArena, expr: &Expr<'a>) -> Option<PropKey<'a>> {
    match expr {
        Expr::Ident(name, _) => Some(PropKey::Str(name)),
        Expr::Undefined(_) => Some(PropKey::Str("undefined")),
        Expr::Member {
            prop: MemberProp::Ident(name),
            ..
        } => Some(PropKey::Str(name)),
        Expr::Member {
            prop: MemberProp::Computed(Expr::Str(value, span)),
            ..
        } => Some(string_key(arena, *value, *span)),
        Expr::OptionalChain(inner, _) => shorthand_key(arena, inner),
        _ => None,
    }
}

/// The prop key for the string `value` (computed when it is not valid UTF-8).
fn string_key<'a>(arena: &'a ParseArena, value: Literal<'a>, span: Span) -> PropKey<'a> {
    match value.as_str() {
        Some(text) => PropKey::Str(text),
        None => PropKey::Computed(node(arena, Expr::Str(value, span))),
    }
}

/// `value` as a call argument or array element.
const fn array_elem(child: CallArg<'_>) -> ArrayElem<'_> {
    match child {
        CallArg::Expr(expr) => ArrayElem::Expr(expr),
        CallArg::Spread(expr) => ArrayElem::Spread(expr),
    }
}

/// An element's parsed parts, before lowering.
struct Element<'a> {
    /// The tag; `None` for a fragment.
    tag: Option<Expr<'a>>,
    props: BumpVec<'a, ObjectProp<'a>>,
    /// The index in `props` of the `key` prop.
    key: Option<usize>,
    /// The index in `props` of the first spread.
    first_spread: Option<usize>,
    children: BumpVec<'a, CallArg<'a>>,
    /// From the `<` to the last `>`.
    span: Span,
}

impl<'a> Parser<'a> {
    /// At a `<` that did not lex as a JSX element in a JSX file: why not, should the `<`
    /// turn out to start an expression.
    pub(super) fn jsx_failure_here(&self) -> Option<CompileError> {
        self.jsx.as_ref()?.failures.get(&self.span().start).cloned()
    }

    /// Parses the JSX element or fragment at its [`TokenKind::JsxTagStart`] and lowers it.
    pub(super) fn parse_jsx_element(&mut self) -> PResult<Expr<'a>> {
        let start = self.expect(&TokenKind::JsxTagStart)?;
        self.jsx.as_mut().expect("parsing JSX").parsed_element = true;
        let tag = if self.at(&TokenKind::Gt) {
            None
        } else {
            Some(self.parse_jsx_tag()?)
        };
        let mut element = Element {
            tag: None,
            props: BumpVec::new_in(self.arena),
            key: None,
            first_spread: None,
            children: BumpVec::new_in(self.arena),
            span: start,
        };
        if tag.is_some() {
            self.parse_jsx_props(&mut element)?;
        }
        let name = match tag {
            Some((expr, name)) => {
                element.tag = Some(expr);
                name
            }
            None => String::new(),
        };
        if self.eat(&TokenKind::Slash) {
            self.expect(&TokenKind::Gt)?;
            element.span = self.finish(start);
            return self.lower_jsx(element);
        }
        self.expect(&TokenKind::Gt)?;
        loop {
            match self.peek() {
                TokenKind::JsxText(text) => {
                    let text = Expr::Str(*text, self.span());
                    element.children.push(CallArg::Expr(text));
                    self.advance();
                }
                TokenKind::LBrace => {
                    self.advance();
                    let spread = self.eat(&TokenKind::Ellipsis);
                    if !self.at(&TokenKind::RBrace) {
                        let child = self.with_in(true, Self::parse_expression)?;
                        element.children.push(if spread {
                            CallArg::Spread(child)
                        } else {
                            CallArg::Expr(child)
                        });
                    }
                    self.expect(&TokenKind::RBrace)?;
                }
                TokenKind::JsxTagStart if self.peek_nth(1) == &TokenKind::Slash => {
                    self.advance_by(2);
                    let close = self.span();
                    let closing = if self.at(&TokenKind::Gt) {
                        String::new()
                    } else {
                        self.parse_jsx_closing_name()?
                    };
                    if closing != name {
                        return Err(CompileError::at(
                            format!("Expected closing JSX tag to match opening tag \"<{name}>\""),
                            close,
                        ));
                    }
                    self.expect(&TokenKind::Gt)?;
                    break;
                }
                TokenKind::JsxTagStart => {
                    let child = self.parse_jsx_element()?;
                    element.children.push(CallArg::Expr(child));
                }
                _ => return Err(self.unexpected()),
            }
        }
        element.span = self.finish(start);
        self.lower_jsx(element)
    }

    /// The call `element` compiles to ([`JsxState::lower`]).
    fn lower_jsx(&mut self, element: Element<'a>) -> PResult<Expr<'a>> {
        if let Some(jsx) = self.jsx.as_mut() {
            return Ok(jsx.lower(element));
        }
        Err(self.unexpected())
    }

    /// Consumes a [`TokenKind::JsxName`] in a tag.
    fn jsx_name(&mut self) -> PResult<&'a str> {
        let name = match self.peek() {
            TokenKind::JsxName(name) => *name,
            _ => return Err(self.unexpected()),
        };
        self.advance();
        Ok(name)
    }

    /// An opening tag's name: its expression and its spelling (`A.B`).
    fn parse_jsx_tag(&mut self) -> PResult<(Expr<'a>, String)> {
        let start = self.span();
        let first = self.jsx_name()?;
        let intrinsic = first.contains(['-', ':'])
            || (!self.at(&TokenKind::Dot) && first.starts_with(|c: char| c.is_ascii_lowercase()));
        let mut name = String::from(first);
        if intrinsic {
            let tag = Expr::Str(Literal::text(self.arena.alloc_str(&name)), start);
            return Ok((tag, name));
        }
        let mut tag = if first == "this" {
            Expr::This(start)
        } else {
            // JSX component names are value reads, including for TS import elision.
            self.note_value_ref(self.pos - 1);
            ident_expr(first, start)
        };
        while self.eat(&TokenKind::Dot) {
            let member_span = self.span();
            let member = self.jsx_name()?;
            if member.contains('-') {
                return Err(CompileError::at("Unexpected \"-\"", member_span));
            }
            if member.contains(':') {
                return Err(CompileError::at("Unexpected \":\"", member_span));
            }
            name.push('.');
            name.push_str(member);
            tag = Expr::Member {
                object: node(self.arena, tag),
                prop: MemberProp::Ident(member),
                optional: false,
                span: self.finish(start),
            };
        }
        Ok((tag, name))
    }

    /// A closing tag's name, spelled as [`Self::parse_jsx_tag`] spells it.
    fn parse_jsx_closing_name(&mut self) -> PResult<String> {
        let mut name = String::from(self.jsx_name()?);
        while self.eat(&TokenKind::Dot) {
            name.push('.');
            name.push_str(self.jsx_name()?);
        }
        Ok(name)
    }

    /// The props of an opening tag, up to its `/` or `>`.
    fn parse_jsx_props(&mut self, element: &mut Element<'a>) -> PResult<()> {
        loop {
            let span = self.span();
            match self.peek() {
                TokenKind::JsxName(name) => {
                    let name = *name;
                    self.advance();
                    let is_key = name == "key";
                    if !self.eat(&TokenKind::Eq) {
                        // Bun drops `<li key>` (with a warning): a key needs a value.
                        if !is_key {
                            element.props.push(ObjectProp::KeyValue {
                                key: PropKey::Str(name),
                                value: Expr::Bool(true, span),
                                span,
                            });
                        }
                        continue;
                    }
                    let value = self.parse_jsx_prop_value()?;
                    if is_key {
                        element.key = Some(element.props.len());
                    }
                    element.props.push(ObjectProp::KeyValue {
                        key: PropKey::Str(name),
                        value,
                        span,
                    });
                }
                TokenKind::LBrace => {
                    self.advance();
                    if self.eat(&TokenKind::Ellipsis) {
                        if element.first_spread.is_none() {
                            element.first_spread = Some(element.props.len());
                        }
                        let value = self.with_in(true, Self::parse_assignment)?;
                        element.props.push(ObjectProp::Spread(value, span));
                    } else {
                        let prop = self.parse_jsx_shorthand_prop()?;
                        if matches!(
                            prop,
                            ObjectProp::KeyValue {
                                key: PropKey::Str("key"),
                                ..
                            }
                        ) {
                            element.key = Some(element.props.len());
                        }
                        element.props.push(prop);
                    }
                    self.expect(&TokenKind::RBrace)?;
                }
                _ => return Ok(()),
            }
        }
    }

    /// The value after `name=`: a string or an expression container.
    fn parse_jsx_prop_value(&mut self) -> PResult<Expr<'a>> {
        match self.peek() {
            TokenKind::Str(value) => {
                let value = Expr::Str(*value, self.span());
                self.advance();
                Ok(value)
            }
            TokenKind::LBrace => {
                self.advance();
                let value = self.with_in(true, Self::parse_expression)?;
                self.expect(&TokenKind::RBrace)?;
                Ok(value)
            }
            _ => Err(self.unexpected()),
        }
    }

    /// Bun's prop shorthands inside `{…}`: `{name}`, `{a.name}`, `{a["name"]}` (the value
    /// under its last name) and `{"name"}` (the string under its own name).
    fn parse_jsx_shorthand_prop(&mut self) -> PResult<ObjectProp<'a>> {
        let span = self.span();
        match self.peek() {
            TokenKind::Ident(_) => {
                let value = self.with_in(true, Self::parse_expression)?;
                let Some(key) = shorthand_key(self.arena, &value) else {
                    return Err(CompileError::at(
                        "Invalid JSX prop shorthand, must be identifier, dot or string",
                        span,
                    ));
                };
                Ok(ObjectProp::KeyValue { key, value, span })
            }
            TokenKind::Str(value) => {
                let key = string_key(self.arena, *value, span);
                let value = Expr::Str(*value, span);
                self.advance();
                Ok(ObjectProp::KeyValue { key, value, span })
            }
            _ => Err(self.unexpected()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ParseArena, parse_with_jsx};
    use crate::ast::*;
    use crate::{Dialect, JsxOptions, JsxRuntime, Mode};

    /// `text` as a double-quoted string, escaping only `\\`, `"` and line feeds.
    fn quote(text: &str) -> String {
        format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n"))
    }

    /// `expr` printed as JavaScript (the subset JSX lowers to), keys always quoted.
    fn render(expr: &Expr) -> String {
        let list = |items: Vec<String>| items.join(", ");
        match expr {
            Expr::Null(_) => "null".into(),
            Expr::Undefined(_) => "undefined".into(),
            Expr::Bool(value, _) => value.to_string(),
            Expr::Int(value, _) => value.to_string(),
            Expr::Str(value, _) => quote(value.as_str().unwrap_or("<surrogates>")),
            Expr::Ident(name, _) => name.to_string(),
            Expr::This(_) => "this".into(),
            Expr::Member {
                object,
                prop: MemberProp::Ident(name),
                ..
            } => format!("{}.{name}", render(object)),
            Expr::Call { callee, args, .. } => {
                let args = args
                    .iter()
                    .map(|arg| match arg {
                        CallArg::Expr(expr) => render(expr),
                        CallArg::Spread(expr) => format!("...{}", render(expr)),
                    })
                    .collect();
                format!("{}({})", render(callee), list(args))
            }
            Expr::Array(items, _) => {
                let items = items
                    .iter()
                    .map(|item| match item {
                        ArrayElem::Expr(expr) => render(expr),
                        ArrayElem::Spread(expr) => format!("...{}", render(expr)),
                        ArrayElem::Hole => String::new(),
                    })
                    .collect();
                format!("[{}]", list(items))
            }
            Expr::Object(props, _) => {
                let props = props
                    .iter()
                    .map(|prop| match prop {
                        ObjectProp::KeyValue {
                            key: PropKey::Str(key) | PropKey::Ident(key),
                            value,
                            ..
                        } => format!("{}: {}", quote(key), render(value)),
                        ObjectProp::Spread(expr, _) => format!("...{}", render(expr)),
                        other => format!("{other:?}"),
                    })
                    .collect();
                format!("{{{}}}", list(props))
            }
            other => format!("{other:?}"),
        }
    }

    /// The imports (`source: names`) and the last statement's expression of `source`.
    fn lower_in(source: &str, dialect: Dialect, options: &JsxOptions) -> (Vec<String>, String) {
        let arena = ParseArena::new();
        let program = parse_with_jsx(source, &arena, Mode::Module, dialect, Some(options))
            .unwrap_or_else(|error| panic!("{source:?}: {error}"));
        let imports = program
            .body
            .iter()
            .filter_map(|stmt| match stmt {
                Stmt::Import(decl) => {
                    let names: Vec<String> = decl
                        .specifiers
                        .iter()
                        .map(|specifier| match specifier {
                            ImportSpecifier::Named { imported, local } => format!("{imported} as {local}"),
                            other => format!("{other:?}"),
                        })
                        .collect();
                    Some(format!("{}: {}", decl.source, names.join(", ")))
                }
                _ => None,
            })
            .collect();
        let last = match program.body.last() {
            Some(Stmt::Expr(expr, _)) => render(expr),
            other => panic!("{source:?}: expected an expression statement last, got {other:?}"),
        };
        (imports, last)
    }

    fn dev(source: &str) -> String {
        lower_in(source, Dialect::JavaScript, &JsxOptions::default()).1
    }

    fn prod(source: &str) -> String {
        let options = JsxOptions {
            development: false,
            ..JsxOptions::default()
        };
        lower_in(source, Dialect::JavaScript, &options).1
    }

    fn error(source: &str, dialect: Dialect) -> String {
        let arena = ParseArena::new();
        match parse_with_jsx(source, &arena, Mode::Module, dialect, Some(&JsxOptions::default())) {
            Ok(program) => panic!("{source:?} should be rejected, got {:?}", program.body),
            Err(error) => error.into_diagnostic().message.into(),
        }
    }

    #[test]
    fn automatic_development() {
        assert_eq!(
            dev(r#"<div className="a" key="k" id={x}>hi &amp; there {x} <b/> </div>"#),
            r#".jsxDEV("div", {"className": "a", "id": x, "children": ["hi & there ", x, " ", .jsxDEV("b", {}, undefined, false, undefined, this), " "]}, "k", true, undefined, this)"#
        );
        assert_eq!(
            dev("<><span>a</span>text</>"),
            r#".jsxDEV(.Fragment, {"children": [.jsxDEV("span", {"children": "a"}, undefined, false, undefined, this), "text"]}, undefined, true, undefined, this)"#
        );
        assert_eq!(
            dev(r#"<A.B c:d="e" data-x='y' bool />"#),
            r#".jsxDEV(A.B, {"c:d": "e", "data-x": "y", "bool": true}, undefined, false, undefined, this)"#
        );
        assert_eq!(
            dev("<div>{/* comment */}</div>"),
            r#".jsxDEV("div", {}, undefined, false, undefined, this)"#
        );
        let (imports, _) = lower_in("<><p key={1} {...a} /></>", Dialect::JavaScript, &JsxOptions::default());
        assert_eq!(imports, ["react/jsx-dev-runtime: jsxDEV as .jsxDEV, Fragment as .Fragment"]);
    }

    #[test]
    fn automatic_production() {
        assert_eq!(
            prod(r#"<div key="k">a{b}</div>"#),
            r#".jsxs("div", {"children": ["a", b]}, "k")"#
        );
        assert_eq!(prod("<b/>"), r#".jsx("b", {})"#);
        assert_eq!(prod("<p>{...xs}</p>"), r#".jsxs("p", {"children": [...xs]})"#);
        let options = JsxOptions {
            development: false,
            import_source: "preact".into(),
            ..JsxOptions::default()
        };
        let (imports, _) = lower_in("[<a>{1}{2}</a>, <></>, <b {...c} key={d} />]", Dialect::JavaScript, &options);
        assert_eq!(
            imports,
            [
                "preact/jsx-runtime: jsx as .jsx, jsxs as .jsxs, Fragment as .Fragment",
                "preact: createElement as .createElement",
            ]
        );
    }

    #[test]
    fn props() {
        assert_eq!(
            prod(r"<div {...{a: 1}} />"),
            r#".jsx("div", {"a": 1})"#
        );
        assert_eq!(
            prod(r#"<div {...p} key="z" />"#),
            r#".createElement("div", {...p, "key": "z"})"#
        );
        assert_eq!(
            prod(r#"<div key {foo} {a.b} {"s"} on />"#),
            r#".jsx("div", {"foo": foo, "b": a.b, "s": "s", "on": true})"#
        );
        assert_eq!(
            prod(r#"<p a="x&amp;y" b='multi
  line' c="a\nb" d="é" />"#),
            r#".jsx("p", {"a": "x&y", "b": "multi\n  line", "c": "a\\nb", "d": "é"})"#
        );
        assert_eq!(prod("<this.X />"), r".jsx(this.X, {})");
        assert_eq!(prod("<a.b />"), r".jsx(a.b, {})");
        assert_eq!(prod("<_x />"), r".jsx(_x, {})");
    }

    #[test]
    fn text() {
        assert_eq!(prod("<p>  a  b  </p>"), r#".jsx("p", {"children": "  a  b  "})"#);
        assert_eq!(
            prod("<p>\n  line one  \n     line two\n</p>"),
            r#".jsx("p", {"children": "line one line two"})"#
        );
        assert_eq!(prod("<p>\n</p>"), r#".jsx("p", {})"#);
        assert_eq!(prod("<p>  {1}  </p>"), r#".jsxs("p", {"children": ["  ", 1, "  "]})"#);
        assert_eq!(
            prod("<p>a&nbsp;b &lt;&gt; &#65;&#x42; &unknown; &amp</p>"),
            ".jsx(\"p\", {\"children\": \"a\u{a0}b <> AB &unknown; &amp\"})"
        );
        assert_eq!(prod("<p>a > b }</p>"), r#".jsx("p", {"children": "a > b }"})"#);
        assert_eq!(prod("<p>it's // not a comment</p>"), r#".jsx("p", {"children": "it's // not a comment"})"#);
    }

    #[test]
    fn classic_runtime() {
        let options = JsxOptions {
            runtime: JsxRuntime::Classic,
            ..JsxOptions::default()
        };
        let classic = |source: &str| lower_in(source, Dialect::JavaScript, &options);
        assert_eq!(
            classic(r#"<p a="1">x{1}</p>"#),
            (vec![], r#"React.createElement("p", {"a": "1"}, "x", 1)"#.to_owned())
        );
        assert_eq!(
            classic("<>a<b/></>").1,
            r#"React.createElement(React.Fragment, null, "a", React.createElement("b", null))"#
        );
        assert_eq!(
            dev("/** @jsxRuntime classic @jsx h.c @jsxFrag h.F */ <>{...xs}</>"),
            "h.c(h.F, null, ...xs)"
        );
        assert_eq!(dev("// @jsxRuntime classic\n// @jsx h\n<p/>"), "h(\"p\", null)");
        // In a block comment the argument runs on across the line break, as in Bun: no
        // runtime named "classic\n" exists, so the file stays automatic.
        assert_eq!(
            dev("/*\n * @jsxRuntime classic\n * @jsx h\n */\n<p/>"),
            r#".jsxDEV("p", {}, undefined, false, undefined, this)"#
        );
        // Pragmas anywhere in the file apply to all of it.
        assert_eq!(dev("<p/>;\n/* @jsxRuntime classic */"), "React.createElement(\"p\", null)");
        let (imports, _) = lower_in(
            "// @jsxImportSource preact\n<p/>",
            Dialect::JavaScript,
            &JsxOptions::default(),
        );
        assert_eq!(imports, ["preact/jsx-dev-runtime: jsxDEV as .jsxDEV"]);
    }

    #[test]
    fn typescript() {
        let tsx = |source: &str| lower_in(source, Dialect::TypeScript, &JsxOptions::default()).1;
        assert_eq!(
            tsx("type F = <T>(x: T) => T;\nlet f: <U>(u: U) => void;\n<Foo<string> a=\"1\" />"),
            r#".jsxDEV(Foo, {"a": "1"}, undefined, false, undefined, this)"#
        );
        let arena = ParseArena::new();
        let program = parse_with_jsx(
            "const id = <T,>(x: T) => x; const id2 = <T extends unknown>(x: T): T => x;",
            &arena,
            Mode::Module,
            Dialect::TypeScript,
            Some(&JsxOptions::default()),
        )
        .unwrap();
        assert!(matches!(
            program.body,
            [Stmt::VarDecl { decls: first, .. }, Stmt::VarDecl { decls: second, .. }]
                if matches!(first[0].init, Some(Expr::Arrow { .. }))
                    && matches!(second[0].init, Some(Expr::Arrow { .. }))
        ));
        assert_eq!(error("const a = <T>(x) => x;", Dialect::TypeScript), "Unexpected end of file");
    }

    #[test]
    fn errors() {
        let js = |source: &str| error(source, Dialect::JavaScript);
        assert_eq!(js("<p></q>"), "Expected closing JSX tag to match opening tag \"<p>\"");
        assert_eq!(js("<p>&#X41;</p>"), "Invalid JSX entity escape: #X41");
        assert_eq!(js("<p>&#;</p>"), "Invalid JSX entity escape: #");
        assert_eq!(js("<p>&#1114112;</p>"), "JSX entity escape is too big: #1114112");
        assert_eq!(js("<a.b-c/>"), "Unexpected \"-\"");
        assert_eq!(js("<a.b:c/>"), "Unexpected \":\"");
        assert_eq!(js("<a b=<c/> />"), "Expected \"{\" but found \"<\"");
        assert_eq!(js("const a = <p>\n"), "Unexpected end of file");
        assert_eq!(
            js(r#"<a b="say \"hi\"" />"#),
            "Invalid JSX escape - use XML entity codes quotes or pass a JavaScript string instead"
        );
        assert!(js("<p a={}></p>").contains('}'));
        assert_eq!(
            js("<div x2: />"),
            "Expected identifier after \"x2:\" in namespaced JSX name"
        );
        assert!(error("<div>{<Foo<Bar}</div>", Dialect::TypeScript).contains('>'));
    }

    #[test]
    fn x2_namespaced_attrs_and_elements() {
        assert_eq!(
            prod(r#"<div x2:flip={{ms: 200}} x2:exit="fade" x2:drag x2:retain="alive" x2:preserve-focus />"#),
            r#".jsx("div", {"x2:flip": {"ms": 200}, "x2:exit": "fade", "x2:drag": true, "x2:retain": "alive", "x2:preserve-focus": true})"#
        );
        assert_eq!(
            dev(r#"<div x2:flip={{ms: 200}} x2:exit="fade" x2:drag x2:retain="alive" />"#),
            r#".jsxDEV("div", {"x2:flip": {"ms": 200}, "x2:exit": "fade", "x2:drag": true, "x2:retain": "alive"}, undefined, false, undefined, this)"#
        );
        let classic = JsxOptions {
            runtime: JsxRuntime::Classic,
            ..JsxOptions::default()
        };
        assert_eq!(
            lower_in(
                r#"<div x2:flip={{ms: 200}} x2:exit="fade" x2:drag x2:retain="alive" />"#,
                Dialect::TypeScript,
                &classic,
            )
            .1,
            r#"React.createElement("div", {"x2:flip": {"ms": 200}, "x2:exit": "fade", "x2:drag": true, "x2:retain": "alive"})"#
        );
        assert_eq!(
            prod(r#"<svg:svg><svg:path d="M0 0" /></svg:svg>"#),
            r#".jsx("svg:svg", {"children": .jsx("svg:path", {"d": "M0 0"})})"#
        );
        assert_eq!(
            prod("<Ctx.Provider value={1}><kit.Button disabled /></Ctx.Provider>"),
            r#".jsx(Ctx.Provider, {"value": 1, "children": .jsx(kit.Button, {"disabled": true})})"#
        );
    }

    #[test]
    fn key_edge_cases_and_entities() {
        assert_eq!(
            prod(r#"<div key="a" key="b" id="x" />"#),
            r#".jsx("div", {"id": "x"}, "b")"#
        );
        assert_eq!(
            prod(r#"<div {key} id="x" />"#),
            r#".jsx("div", {"id": "x"}, key)"#
        );
        assert_eq!(
            prod("<div {...p} {key} />"),
            r#".createElement("div", {...p, "key": key})"#
        );
        assert_eq!(
            prod("<p>&#123 &amp; &mdash; &#x1F600;</p>"),
            ".jsx(\"p\", {\"children\": \"&#123 & \u{2014} \u{1f600}\"})"
        );
    }

    #[test]
    fn control_heads_and_tsx_disambiguation() {
        let arena = ParseArena::new();
        let tsx = |source: &str| {
            let _ = parse_with_jsx(source, &arena, Mode::Module, Dialect::TypeScript, Some(&JsxOptions::default()))
                .unwrap_or_else(|err| panic!("{source:?}: {err}"));
        };
        tsx("if (cond) <div />;");
        tsx("while (cond) <div />;");
        tsx("for (const x of xs) <div key={x} />;");
        tsx("const a = <T,>(x: T) => <div />;");
        tsx("const b = <T extends Foo>(x: T) => <div />;");
        tsx("const c = <const T extends readonly string[]>(xs: T) => <span>{xs.length}</span>;");
        tsx("const d = async <T,>(x: T): Promise<T> => x;");
        tsx("const e = <T = number>(x: T) => <div />;");
        tsx("const f = <List<{ id: number }> items={xs} />;");
        tsx("const g = <Ctx.Provider<string> value=\"ok\" />;");
        tsx("const h = <div /> as JSX.Element;");
        tsx("const i = useState<number>(0); const j = useRef<HTMLDivElement | null>(null);");
        // Member calls named like keywords still divide after `)`.
        tsx("const k = obj.if(1) / 2;");
    }
}
