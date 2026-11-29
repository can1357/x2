//! A JavaScript source backend for the native parser. JSX lowering and type erasure
//! are shared with the bytecode backend; this backend keeps ESM declarations as ESM.

use std::collections::HashSet;
use std::fmt::Write;

use crate::ast::*;
use crate::codegen::{Body, FunctionHead};
use crate::{CompileError, Dialect, JsxOptions, Mode, ParseScratch, parser, scope};

mod bundle;
mod expr;
mod stmt;

pub use bundle::prepare_bundle;
pub use crate::parser::minify::minify_bundle;
use bundle::{Link, write_string};

/// Transpile one JS/TS file, optionally accepting JSX with the given runtime settings.
///
/// # Errors
/// A syntax or binding error with its source position.
pub fn transform(source: &str, dialect: Dialect, jsx: Option<&JsxOptions>) -> Result<String, CompileError> {
    let arena = ParseScratch::new(source.len());
    let mut attributes = Vec::new();
    let program = parser::parse_source(source, &arena, Mode::Module, dialect, jsx, Some(&mut attributes))?;
    let table = scope::analyze(&program, Mode::Module)?;
    let mut prefix = String::new();
    let mut printer = Printer::new(source, &table, source.len(), &mut prefix);
    printer.attributes = attributes;
    printer.stmts(program.body);
    Ok(printer.out)
}

struct Printer<'a> {
    out: String,
    source: &'a str,
    table: &'a scope::ScopeTable<'a>,
    // Generated names must avoid the whole module, so every callable can use the same prefix.
    prefix: &'a mut String,
    objects: HashSet<scope::BindingId>,
    exported_objects: HashSet<scope::BindingId>,
    super_init: Option<u32>,
    attributes: Vec<Span>,
    link: Option<Link<'a>>,
}

/// Emits executable JS for the implicit `Function.prototype.toString()` source of a TS/JSX unit.
pub(crate) fn callable_source(
    source: &str, size: usize, table: &scope::ScopeTable, func: scope::FuncId, body: Body<'_>, prefix: &mut String,
) -> String {
    let mut p = Printer::new(source, table, size, prefix);
    let scope = &table.funcs[func];
    match body {
        Body::Function { head, params, body } => match head {
            FunctionHead::Function(name) => p.function(name, params, body, scope.is_async, scope.is_generator),
            FunctionHead::Method(key, kind) => p.method(key, kind, scope.is_async, scope.is_generator, params, body),
            FunctionHead::Arrow => p.arrow(params, &ArrowBody::Block(body), scope.is_async),
        },
        Body::Arrow { params, body } => p.arrow(params, &ArrowBody::Expr(body), scope.is_async),
        Body::Ctor { class, .. } => p.class(class.source_name, class.super_class, class.members),
        _ => unreachable!("only callable units have source"),
    }
    p.out
}

impl<'a> Printer<'a> {
    fn new(source: &'a str, table: &'a scope::ScopeTable<'a>, size: usize, prefix: &'a mut String) -> Self {
        Self {
            out: String::with_capacity(size), source, table, attributes: Vec::new(),
            prefix, objects: HashSet::new(), exported_objects: HashSet::new(), super_init: None, link: None,
        }
    }

    fn declaration(&mut self, name: &str, span: Span) {
        if !self.linked_binding(self.table.decls.get(span.start)) { self.ident(name); }
    }

    fn arrow(&mut self, params: &[Param<'_>], body: &ArrowBody<'_>, is_async: bool) {
        if is_async { self.put("async "); }
        self.params(params);
        self.put(" => ");
        match body {
            ArrowBody::Block(stmts) => self.block(stmts),
            ArrowBody::Expr(e) => self.expr(e),
        }
    }
}

impl Printer<'_> {
    fn put(&mut self, text: &str) { self.out.push_str(text); }
    fn comma(&mut self, index: usize) { if index != 0 { self.put(", "); } }

    fn generated(&mut self, suffix: &str) {
        if self.mark(bundle::GENERATED) {
            self.put(suffix);
            return;
        }
        if self.prefix.is_empty() {
            self.prefix.push_str("$x2$");
            while self.source.contains(self.prefix.as_str()) || self.table.bindings.iter().any(|b| b.name.starts_with(self.prefix.as_str())) {
                self.prefix.push('$');
            }
        }
        self.out.push_str(self.prefix);
        self.put(suffix);
    }

    fn ident(&mut self, name: &str) {
        if let Some(hidden) = name.strip_prefix('.') { self.generated(hidden); } else { self.put(name); }
    }

    fn object_param(&mut self, id: usize) { self.generated("ns"); write!(self.out, "{id}").unwrap(); }

    fn reference(&mut self, name: &str, span: Span) {
        if let Some(id) = self.table.refs.get(span.start) {
            let binding = &self.table.bindings[id];
            if let Some(owner) = binding.ns_mirror {
                self.object_param(owner);
                self.key_access(name);
                return;
            }
            if binding.kind == scope::BindKind::Param && self.table.funcs[binding.owner].kind == scope::FuncKind::Namespace {
                self.object_param(id);
                return;
            }
            if self.linked_binding(Some(id)) { return; }
        } else if name == "require" && let Some(link) = &mut self.link {
            link.runtime_require = true;
        }
        self.ident(name);
    }

    fn string(&mut self, s: &str) { write_string(&mut self.out, s); }
    fn module_name(&mut self, name: &str) {
        let mut bytes = name.bytes();
        if bytes.next().is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, b'_' | b'$')) &&
            bytes.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$')) {
            self.put(name);
        } else { self.string(name); }
    }
    fn key_access(&mut self, name: &str) { self.put("["); self.string(name); self.put("]"); }
    fn number(&mut self, value: f64) {
        if value.is_infinite() { self.put(if value.is_sign_positive() { "1e999" } else { "-1e999" }); }
        else if value.is_nan() { self.put("(0/0)"); }
        else { write!(self.out, "{value}").unwrap(); }
    }
    fn key(&mut self, key: &PropKey<'_>) {
        match key {
            PropKey::Ident(s) => self.put(s), PropKey::Str(s) => self.string(s),
            PropKey::Private(s) => { self.put("#"); self.put(s); }
            PropKey::Num(n) => self.number(*n),
            PropKey::Computed(e) => { self.put("["); self.expr(e); self.put("]"); }
        }
    }

    fn pattern(&mut self, pat: &Pattern<'_>, target: bool) {
        match pat {
            Pattern::Ident(s, span) => {
                if target { self.link_write(s, *span); self.reference(s, *span); }
                else if !self.linked_binding(self.table.refs.get(span.start)) { self.ident(s); }
            }
            Pattern::Member(e, _) => {
                if target { self.link_write_expr(e); }
                self.expr(e);
            }
            Pattern::Array { elems, .. } => {
                self.put("[");
                for (i, el) in elems.iter().enumerate() {
                    self.comma(i);
                    match el {
                        None => (),
                        Some(ArrayPatElem::Rest(p)) => { self.put("..."); self.pattern(p, target); }
                        Some(ArrayPatElem::Elem { pat, default }) => { self.pattern(pat, target); self.init(default.as_ref()); }
                    }
                }
                if matches!(elems.last(), Some(None)) { self.put(","); }
                self.put("]");
            }
            Pattern::Object { props, rest, .. } => {
                self.put("{");
                for (i, p) in props.iter().enumerate() {
                    self.comma(i); self.key(&p.key); self.put(": "); self.pattern(&p.value, target); self.init(p.default.as_ref());
                }
                if let Some(rest) = rest { self.comma(props.len()); self.put("..."); self.pattern(rest, target); }
                self.put("}");
            }
        }
    }
    fn init(&mut self, expr: Option<&Expr<'_>>) { if let Some(e) = expr { self.put(" = "); self.expr(e); } }

    fn binding_init(&mut self, pat: &Pattern<'_>, expr: Option<&Expr<'_>>) {
        if let (Pattern::Ident(name, span), Some(e)) = (pat, expr)
            && self.is_linked(self.table.refs.get(span.start))
            && matches!(e, Expr::Arrow { .. } | Expr::ClassExpr(ClassExpr { name: None, .. }) | Expr::FuncExpr(FuncExpr { name: None, .. }))
        {
            // Renaming the binding must not also rename its anonymous initializer.
            self.put(" = ({["); self.string(name); self.put("]: ");
            self.expr(e); self.put("})"); self.key_access(name);
        } else { self.init(expr); }
    }
    fn params(&mut self, params: &[Param<'_>]) {
        self.put("(");
        for (i,p) in params.iter().enumerate() {
            self.comma(i); if p.is_rest { self.put("..."); } self.pattern(&p.pat, false); self.init(p.default.as_ref());
        }
        self.put(")");
    }
    fn function(&mut self, name: Option<&str>, params: &[Param<'_>], body: &[Stmt<'_>], async_: bool, gen_: bool) {
        if async_ { self.put("async "); } self.put("function"); if gen_ { self.put("*"); }
        if let Some(s) = name { self.put(" "); self.ident(s); }
        self.params(params); self.block(body);
    }
    fn method(&mut self, key: &PropKey<'_>, kind: MethodKind, async_: bool, gen_: bool, params: &[Param<'_>], body: &[Stmt<'_>]) {
        if async_ { self.put("async "); }
        self.put(match kind { MethodKind::Method => "", MethodKind::Get => "get ", MethodKind::Set => "set " });
        if gen_ { self.put("*"); } self.key(key); self.params(params); self.block(body);
    }
    fn super_init_name(&mut self, id: u32) { self.generated("init"); write!(self.out, "{id}").unwrap(); }
    fn param_stores(&mut self, params: &[Param<'_>]) {
        for name in params.iter().filter_map(|p| p.prop_assign) {
            self.put("this."); self.put(name); self.put(" = "); self.put(name); self.put(";\n");
        }
    }
    fn class(&mut self, name: Option<&str>, extends: Option<&Expr<'_>>, members: &[ClassMember<'_>]) {
        self.put("class"); if let Some(n) = name { self.put(" "); self.ident(n); }
        if let Some(e) = extends { self.put(" extends ("); self.expr(e); self.put(")"); }
        self.put(" {\n");
        for m in members {
            match m {
                ClassMember::Constructor { params, body, span } => {
                    self.put("constructor"); self.params(params);
                    let saved = self.super_init.take();
                    if params.iter().any(|p| p.prop_assign.is_some()) {
                        self.put("{\n");
                        if extends.is_some() {
                            self.put("const "); self.super_init_name(span.start); self.put(" = () => {\n");
                            self.param_stores(params); self.put("return this;\n};\n"); self.super_init = Some(span.start);
                        } else { self.param_stores(params); }
                        self.stmts(body); self.put("}");
                    } else { self.block(body); }
                    self.super_init = saved;
                }
                ClassMember::Method { key, kind, is_static, is_async, is_generator, params, body, .. } => {
                    if *is_static { self.put("static "); } self.method(key,*kind,*is_async,*is_generator,params,body);
                }
                ClassMember::Field { key, is_static, value, .. } => {
                    if *is_static { self.put("static "); } self.key(key); self.init(value.as_ref()); self.put(";");
                }
                ClassMember::StaticBlock(body, _) => { self.put("static "); self.block(body); }
            }
            self.put("\n");
        }
        self.put("}");
    }
}
