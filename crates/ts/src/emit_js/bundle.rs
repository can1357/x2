//! Scope-aware input to the JavaScript linker. Text fragments carry binding IDs,
//! not textual placeholders, so quoted strings and nested scopes need no rewriting.

use std::collections::HashSet;
use std::fmt::Write;

use super::Printer;
use crate::ast::*;
use crate::{CompileError, Dialect, JsxOptions, Mode, ParseScratch, parser, scope};

pub(super) const GENERATED: i64 = -1;

pub(super) struct Link<'a> {
    top: HashSet<scope::BindingId>,
    marks: Vec<(usize, Mark)>,
    requests: Vec<([u32; 2], &'static str, Option<String>)>,
    names: Vec<(scope::BindingId, String)>,
    defines: Vec<&'a str>,
    bad_write: Option<Span>,
    import_meta: bool,
    pub(super) runtime_require: bool,
}

#[derive(Clone, Copy)]
enum Mark {
    Binding(i64),
    Request { index: usize, whole: bool },
}

/// Parses and prints a module, returning the binding sites and linking records as JSON.
/// `defines` is a newline-separated list of static global property paths.
#[must_use]
pub fn prepare_bundle(source: &str, dialect: Dialect, jsx: Option<&JsxOptions>, defines: &str) -> String {
    match prepare(source, dialect, jsx, defines) {
        Ok(data) => data,
        Err(error) => {
            let mut data = format!("{{\"line\":{},\"column\":{},\"error\":", error.line, error.column);
            write_string(&mut data, &error.message);
            data.push('}');
            data
        }
    }
}

fn prepare(source: &str, dialect: Dialect, jsx: Option<&JsxOptions>, defines: &str) -> Result<String, CompileError> {
    let arena = ParseScratch::new(source.len());
    let program = parser::parse_source(source, &arena, Mode::Module, dialect, jsx, None)?;
    if let Some(span) = program.top_level_return {
        return Err(CompileError::at("Bundling top-level CommonJS return is not supported", span));
    }
    let table = scope::analyze(&program, Mode::Module)?;
    if !table.direct_evals.is_empty() {
        return Err(CompileError::at("Bundling direct eval is not supported", program.body[0].span()));
    }
    let root = &table.funcs[scope::MODULE];
    let mut prefix = String::new();
    let mut p = Printer::new(source, &table, source.len(), &mut prefix);
    p.link = Some(Link {
        top: root.body_bindings.iter().copied().collect(), marks: Vec::new(), requests: Vec::new(),
        names: Vec::new(), defines: defines.lines().collect(), bad_write: None, import_meta: false, runtime_require: false,
    });
    let mut json = String::from("{\"dependencies\":[");
    let mut exports = Vec::new();
    let mut deps = 0;
    let mut lines = Vec::new();
    let mut pure = Vec::new();
    let mut shebang = None;
    if source.starts_with("#!") { shebang = source.lines().next(); }
    let exported_locals: HashSet<_> = program.body.iter().flat_map(|stmt| match stmt {
        Stmt::Export(ExportDecl::Named { decl: None, specifiers, source: None, .. }, _) => *specifiers,
        _ => &[],
    }).map(|s| s.local).collect();
    for stmt in program.body {
        let span = stmt.span();
        let before = p.out.len();
        match stmt {
            Stmt::Import(d) => {
                let bindings = &table.imports[&d.span.start];
                let kept = |id: usize| dialect == Dialect::JavaScript || table.bindings[id].referenced ||
                    exported_locals.contains(table.bindings[id].name.as_ref());
                if !bindings.is_empty() && !bindings.iter().copied().any(kept) { continue; }
                dependency(&mut json, &mut deps, d.source, d.with_type, span);
                let mut first = true;
                for (spec, &id) in d.specifiers.iter().zip(bindings) {
                    if !kept(id) { continue; }
                    separator(&mut json, first);
                    first = false;
                    write!(json, "[{id},").unwrap();
                    match spec {
                        ImportSpecifier::Default(_) => write_string(&mut json, "default"),
                        ImportSpecifier::Named { imported, .. } => write_string(&mut json, imported),
                        ImportSpecifier::Namespace(_) => json.push_str("null"),
                    }
                    json.push(']');
                }
                json.push_str("]]" );
            }
            Stmt::Export(d, _) => match d {
                ExportDecl::Named { decl: Some(decl), .. } => {
                    declaration_exports(&table, decl, &mut exports);
                    p.stmt(decl);
                }
                ExportDecl::Named { specifiers, source: Some(source), with_type, .. } => {
                    let index = deps;
                    dependency(&mut json, &mut deps, source, *with_type, span);
                    json.push_str("]]" );
                    for s in *specifiers { exports.push((Some(s.exported), index, Some(Some(s.local)))); }
                }
                ExportDecl::Named { specifiers, .. } => for s in *specifiers {
                    if let Some(&id) = root.body_bindings.iter().find(|&&id| table.bindings[id].name == s.local) {
                        exports.push((Some(s.exported), id, None));
                    } else if dialect == Dialect::JavaScript {
                        return Err(CompileError::at(format!("No matching local export {:?}", s.local), s.span));
                    }
                },
                ExportDecl::All { alias, source, with_type } => {
                    exports.push((*alias, deps, Some(None)));
                    dependency(&mut json, &mut deps, source, *with_type, span);
                    json.push_str("]]" );
                }
                ExportDecl::DefaultExpr(e) => {
                    let id = table.bindings.len();
                    exports.push((Some("default"), id, None));
                    p.put("const "); p.mark(id as i64); p.put(" = ");
                    if matches!(e, Expr::Arrow { .. } | Expr::ClassExpr(ClassExpr { name: None, .. }) | Expr::FuncExpr(FuncExpr { name: None, .. })) {
                        p.put("({default: "); p.expr(e); p.put("}).default");
                    } else { p.expr(e); }
                    p.put(";");
                }
                ExportDecl::DefaultFunc(f) => {
                    let id = f.name.and_then(|_| table.decls.get(f.span.start)).unwrap_or(table.bindings.len());
                    exports.push((Some("default"), id, None));
                    p.print_link_function(id, f.name.unwrap_or("default"), f.params, f.body, f.is_async, f.is_generator);
                }
                ExportDecl::DefaultClass(c) => {
                    let id = c.name.and_then(|_| table.decls.get(c.span.start)).unwrap_or(table.bindings.len());
                    exports.push((Some("default"), id, None));
                    p.put("let "); p.mark(id as i64); p.put(" = ");
                    if c.name.is_none() { p.put("({default: "); }
                    p.class(c.name, c.super_class, c.members);
                    if c.name.is_none() { p.put("}).default"); }
                    p.put(";");
                }
                ExportDecl::Declare(_) => {}
            },
            _ => p.stmt(stmt),
        }
        if p.out.len() != before {
            if let Some(id) = removable_binding(stmt, &table) { pure.push((lines.len(), id)); }
            lines.push((before, span.line));
            p.put("\n");
        }
    }
    let link = p.link.take().unwrap();
    if let Some(span) = link.bad_write {
        return Err(CompileError::at("Cannot assign to an import or a replaced define", span));
    }
    json.push_str("],\"exports\":[");
    for (i, (name, id, origin)) in exports.into_iter().enumerate() {
        separator(&mut json, i == 0);
        json.push('['); optional_string(&mut json, name); write!(json, ",{id}").unwrap();
        if let Some(origin) = origin { json.push(','); optional_string(&mut json, origin); }
        json.push(']');
    }
    json.push_str("],\"code\":[");
    let mut marks = link.marks.into_iter().peekable();
    for (i, (at, line)) in lines.iter().copied().enumerate() {
        separator(&mut json, i == 0);
        write!(json,"[{line}").unwrap();
        let end = lines.get(i + 1).map_or(p.out.len(), |&(end, _)| end);
        let mut start = at;
        while let Some((offset, id)) = marks.next_if(|&(offset, _)| offset < end) {
            if start < offset { json.push(','); write_string(&mut json, &p.out[start..offset]); }
            match id {
                Mark::Binding(id) => write!(json, ",{id}").unwrap(),
                Mark::Request { index, whole } => write!(json, ",[{index},{whole}]").unwrap(),
            }
            start = offset;
        }
        if start < end { json.push(','); write_string(&mut json, &p.out[start..end]); }
        json.push(']');
    }
    json.push_str("],\"pure\":[");
    for (i, (row, id)) in pure.into_iter().enumerate() {
        separator(&mut json, i == 0);
        write!(json, "[{row},{id}]").unwrap();
    }
    json.push_str("],\"names\":[");
    for (i, (id, name)) in link.names.into_iter().enumerate() {
        separator(&mut json, i == 0);
        write!(json, "[{id},").unwrap(); write_string(&mut json, &name); json.push(']');
    }
    json.push_str("],\"requests\":[");
    for (i, (position, kind, name)) in link.requests.into_iter().enumerate() {
        separator(&mut json, i == 0);
        json.push('['); write_string(&mut json, kind); json.push(','); optional_string(&mut json, name.as_deref());
        write!(json, ",{},{}]", position[0], position[1]).unwrap();
    }
    write!(json, "],\"async\":{},\"requires\":{},\"meta\":{},\"cjs\":{},\"shebang\":", root.is_async, link.runtime_require, link.import_meta,
        table.needs_commonjs_wrapper && !program.has_export && deps == 0).unwrap();
    optional_string(&mut json, shebang);
    json.push('}');
    Ok(json)
}

// A false negative costs bytes; a false positive discards initialization effects.
fn removable_binding(stmt: &Stmt<'_>, table: &scope::ScopeTable<'_>) -> Option<usize> {
    fn inert(expr: &Expr<'_>) -> bool {
        matches!(expr, Expr::Null(..) | Expr::Undefined(..) | Expr::Bool(..) | Expr::Int(..) | Expr::Float(..) |
            Expr::BigInt(..) | Expr::Str(..) | Expr::Arrow { .. } | Expr::FuncExpr(..))
    }
    match stmt {
        Stmt::Export(ExportDecl::Named { decl: Some(decl), .. }, _) => removable_binding(decl, table),
        Stmt::Export(ExportDecl::DefaultExpr(e), _) if inert(e) => Some(table.bindings.len()),
        Stmt::Export(ExportDecl::DefaultFunc(f), _) => Some(f.name.and_then(|_| table.decls.get(f.span.start)).unwrap_or(table.bindings.len())),
        Stmt::FuncDecl(f) => table.decls.get(f.span.start),
        Stmt::VarDecl { decls: [d], .. } if d.init.as_ref().is_none_or(inert) =>
            if let Pattern::Ident(_, span) = &d.pat { table.refs.get(span.start) } else { None },
        _ => None,
    }
}

fn separator(out: &mut String, first: bool) { if !first { out.push(','); } }
fn optional_string(out: &mut String, text: Option<&str>) {
    if let Some(text) = text { write_string(out, text); } else { out.push_str("null"); }
}

fn dependency(out: &mut String, count: &mut usize, source: &str, loader: Option<&str>, span: Span) {
    separator(out, *count == 0); *count += 1;
    out.push('['); write_string(out, source); out.push(','); optional_string(out, loader);
    write!(out, ",{},{},[", span.line, span.col).unwrap();
}

// The optional name is absent for `export *`; the optional origin distinguishes local
// bindings from re-exports, with a null imported name representing a namespace.
type Export<'a> = (Option<&'a str>, usize, Option<Option<&'a str>>);

fn declaration_exports<'a>(table: &scope::ScopeTable<'a>, stmt: &Stmt<'a>, exports: &mut Vec<Export<'a>>) {
    match stmt {
        Stmt::VarDecl { decls, .. } => for d in *decls { pattern_exports(table, &d.pat, exports); },
        Stmt::FuncDecl(FuncDecl { name, span, .. }) | Stmt::ClassDecl(ClassDecl { name, span, .. }) |
        Stmt::EnumDecl { name, span, .. } | Stmt::NamespaceDecl { name, span, .. } => exports.push((Some(name), table.decls.at(span.start), None)),
        _ => unreachable!("named export declaration"),
    }
}

fn pattern_exports<'a>(table: &scope::ScopeTable<'a>, pat: &Pattern<'a>, exports: &mut Vec<Export<'a>>) {
    match pat {
        Pattern::Ident(name, span) => exports.push((Some(name), table.refs.at(span.start), None)),
        Pattern::Array { elems, .. } => for e in elems.iter().flatten() {
            match e {
                ArrayPatElem::Rest(p) => pattern_exports(table, p, exports),
                ArrayPatElem::Elem { pat, .. } => pattern_exports(table, pat, exports),
            }
        },
        Pattern::Object { props, rest, .. } => {
            for p in *props { pattern_exports(table, &p.value, exports); }
            if let Some(p) = rest { pattern_exports(table, p, exports); }
        }
        Pattern::Member(..) => unreachable!("declaration pattern"),
    }
}

impl Printer<'_> {
    pub(super) fn is_linked(&self, id: Option<scope::BindingId>) -> bool {
        self.link.as_ref().is_some_and(|link| id.is_some_and(|id| link.top.contains(&id)))
    }

    pub(super) fn linked_binding(&mut self, id: Option<scope::BindingId>) -> bool {
        self.is_linked(id) && self.mark(id.unwrap() as i64)
    }

    pub(super) fn mark(&mut self, id: i64) -> bool {
        if let Some(link) = &mut self.link {
            link.marks.push((self.out.len(), Mark::Binding(id)));
            true
        } else { false }
    }

    pub(super) fn link_function(&mut self, name: &str, span: Span, params: &[Param<'_>], body: &[Stmt<'_>], async_: bool, gen_: bool) -> bool {
        let id = self.table.decls.get(span.start);
        if !self.is_linked(id) { return false; }
        self.print_link_function(id.unwrap(), name, params, body, async_, gen_);
        true
    }

    fn print_link_function(&mut self, id: scope::BindingId, name: &str, params: &[Param<'_>], body: &[Stmt<'_>], async_: bool, gen_: bool) {
        self.link.as_mut().unwrap().names.push((id, name.to_owned()));
        if async_ { self.put("async "); }
        self.put(if gen_ { "function* " } else { "function " });
        self.mark(id as i64); self.params(params); self.block(body);
    }

    fn request(&mut self, kind: &'static str, arg: &Expr<'_>, whole: bool) -> bool {
        let Some(link) = &mut self.link else { return false; };
        let span = arg.span();
        let name = if let Expr::Str(s, _) = arg { s.as_str().map(str::to_owned) } else { None };
        let marked = name.is_some();
        if marked {
            link.marks.push((self.out.len(), Mark::Request { index: link.requests.len(), whole }));
        }
        link.requests.push(([span.line, span.col], kind, name));
        marked
    }

    pub(super) fn link_dynamic(&mut self, arg: &Expr<'_>, whole: bool) -> bool { self.request("dynamic-import", arg, whole) }

    pub(super) fn link_require(&mut self, callee: &Expr<'_>, args: &[CallArg<'_>]) -> bool {
        let (callee, kind) = match callee {
            Expr::Member { object, prop: MemberProp::Ident("resolve"), .. } => (*object, "require-resolve"),
            _ => (callee, "require-call"),
        };
        if matches!(callee, Expr::Ident("require", span) if self.table.refs.get(span.start).is_none()) &&
            let Some(CallArg::Expr(arg)) = args.first() {
            self.request(kind, arg, args.len() == 1)
        } else { false }
    }

    fn matches_define(&self, expr: &Expr<'_>, name: &str) -> bool {
        match expr {
            Expr::Ident(s, span) => *s == name && self.table.refs.get(span.start).is_none(),
            Expr::Member { object, prop: MemberProp::Ident(s), optional: false, .. } => {
                name.rsplit_once('.').is_some_and(|(rest, tail)| *s == tail && self.matches_define(object, rest))
            }
            _ => false,
        }
    }

    pub(super) fn link_define(&mut self, expr: &Expr<'_>) -> bool {
        let Some(link) = &self.link else { return false; };
        if matches!(expr, Expr::Ident(..) | Expr::Member { .. }) &&
            let Some(index) = link.defines.iter().position(|name| self.matches_define(expr, name)) {
            return self.mark(-2 - index as i64);
        }
        false
    }

    pub(super) fn link_import_meta(&mut self) {
        if let Some(link) = &mut self.link { link.import_meta = true; }
    }

    pub(super) fn link_write_expr(&mut self, expr: &Expr<'_>) {
        if let Some(link) = &self.link && link.defines.iter().any(|name| self.matches_define(expr, name)) {
            self.link.as_mut().unwrap().bad_write = Some(expr.span());
        }
    }

    pub(super) fn link_write(&mut self, name: &str, span: Span) {
        let Some(link) = &mut self.link else { return; };
        let bad = if let Some(id) = self.table.refs.get(span.start) {
            self.table.bindings[id].kind == scope::BindKind::Import
        } else { link.defines.contains(&name) };
        if bad { link.bad_write = Some(span); }
    }
}

pub(super) fn write_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""), '\\' => out.push_str("\\\\"), '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"), '\t' => out.push_str("\\t"),
            '\0'..='\u{1f}' | '\u{2028}' | '\u{2029}' => write!(out, "\\u{:04x}", u32::from(c)).unwrap(),
            _ => out.push(c),
        }
    }
    out.push('"');
}
