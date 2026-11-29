use super::Printer;
use crate::ast::*;
use crate::scope::{self, BindKind, EnumValue};

impl Printer<'_> {
    pub(super) fn stmts(&mut self, body: &[Stmt<'_>]) { for s in body { self.stmt(s); self.put("\n"); } }
    pub(super) fn block(&mut self, body: &[Stmt<'_>]) { self.put("{\n"); self.stmts(body); self.put("}"); }
    fn var_kind(&mut self, kind: VarKind) { self.put(match kind {
        VarKind::Var => "var ", VarKind::Let => "let ", VarKind::Const => "const ",
        VarKind::Using => "using ", VarKind::AwaitUsing => "await using ",
    }); }
    fn vars(&mut self, kind: VarKind, decls: &[VarDeclarator<'_>]) {
        self.var_kind(kind);
        for (i,d) in decls.iter().enumerate() { self.comma(i); self.pattern(&d.pat,false); self.binding_init(&d.pat,d.init.as_ref()); }
    }
    fn test(&mut self, expr: &Expr<'_>) { self.put("("); self.expr(expr); self.put(") "); }
    pub(super) fn stmt(&mut self, stmt: &Stmt<'_>) {
        match stmt {
            Stmt::Block(s,_) => self.block(s), Stmt::Empty(_) => self.put(";"), Stmt::Debugger(_) => self.put("debugger;"),
            Stmt::VarDecl { kind, decls, .. } => { self.vars(*kind,decls); self.put(";"); }
            Stmt::FuncDecl(f) => {
                if !self.link_function(f.name, f.span, f.params, f.body, f.is_async, f.is_generator) {
                    self.function(Some(f.name),f.params,f.body,f.is_async,f.is_generator);
                }
            }
            Stmt::ClassDecl(c) => {
                if self.is_linked(self.table.decls.get(c.span.start)) {
                    self.put("let "); self.declaration(c.name, c.span); self.put(" = ");
                    self.class(Some(c.name),c.super_class,c.members); self.put(";");
                } else { self.class(Some(c.name),c.super_class,c.members); }
            }
            Stmt::EnumDecl { .. } | Stmt::NamespaceDecl { .. } => self.ts_object(stmt,false),
            Stmt::Export(decl,span) => self.export(decl,*span), Stmt::Import(decl) => self.import(decl),
            Stmt::Expr(e,span) => {
                // Keep raw directive spelling. In particular an escaped "use strict" or
                // a parenthesized string must not become a strict-mode directive.
                if let Expr::Str(_,es) = e {
                    let raw = self.source.get(es.start as usize..es.end as usize).unwrap_or("");
                    if raw.starts_with(['\'', '"']) && span.start == es.start { self.put(raw); }
                    else { self.put("("); self.expr(e); self.put(")"); }
                } else { self.expr(e); }
                self.put(";");
            }
            Stmt::Return(e,_) => { self.put("return"); if let Some(e) = e { self.put(" "); self.expr(e); } self.put(";"); }
            Stmt::Throw(e,_) => { self.put("throw "); self.expr(e); self.put(";"); }
            Stmt::Break(label,_) | Stmt::Continue(label,_) => {
                self.put(if matches!(stmt, Stmt::Break(..)) { "break" } else { "continue" });
                if let Some(label) = label { self.put(" "); self.put(label); } self.put(";");
            }
            Stmt::Labeled { label, body, .. } => { self.put(label); self.put(": "); self.stmt(body); }
            Stmt::If { test, consequent, alternate, .. } => { self.put("if "); self.test(test); self.stmt(consequent);
                if let Some(s) = alternate { self.put(" else "); self.stmt(s); } }
            Stmt::While { test, body, .. } => { self.put("while "); self.test(test); self.stmt(body); }
            Stmt::DoWhile { body, test, .. } => { self.put("do "); self.stmt(body); self.put(" while "); self.test(test); self.put(";"); }
            Stmt::For { init, test, update, body, .. } => {
                self.put("for ("); match init { Some(ForInit::Expr(e)) => self.expr(e),
                    Some(ForInit::VarDecl { kind, decls, .. }) => self.vars(*kind,decls), None => () }
                self.put("; "); if let Some(e) = test { self.expr(e); } self.put("; "); if let Some(e) = update { self.expr(e); }
                self.put(") "); self.stmt(body);
            }
            Stmt::ForIn { left, right, body, .. } | Stmt::ForOf { left, right, body, .. } => {
                self.put(if matches!(stmt, Stmt::ForOf { is_await: true, .. }) { "for await (" } else { "for (" });
                match left { ForEachLeft::VarDecl { kind, pat, .. } => { self.var_kind(*kind); self.pattern(pat,false); }
                    ForEachLeft::Pattern(p) => self.pattern(p,true) }
                self.put(if matches!(stmt, Stmt::ForOf { .. }) { " of " } else { " in " }); self.expr(right); self.put(") "); self.stmt(body);
            }
            Stmt::Switch { discriminant, cases, .. } => {
                self.put("switch "); self.test(discriminant); self.put("{\n");
                for case in *cases { if let Some(test) = &case.test { self.put("case "); self.expr(test); } else { self.put("default"); }
                    self.put(":\n"); self.stmts(case.body); } self.put("}");
            }
            Stmt::Try { block, handler, finalizer, .. } => { self.put("try "); self.block(block);
                if let Some(h) = handler { self.put(" catch "); if let Some(p) = &h.param { self.put("("); self.pattern(p,false); self.put(") "); }
                    self.block(h.body); }
                if let Some(body) = finalizer { self.put(" finally "); self.block(body); } }
        }
    }
    fn module_source(&mut self, source: &str, decl: Span) {
        self.string(source);
        let i = self.attributes.partition_point(|a| a.start < decl.start);
        if let Some(span) = self.attributes.get(i).filter(|a| a.end <= decl.end) {
            let attrs = &self.source[span.start as usize..span.end as usize];
            self.put(" with "); self.put(attrs);
        }
        self.put(";");
    }
    fn import(&mut self, d: &ImportDecl<'_>) {
        self.put("import "); let mut named = false;
        for (i, spec) in d.specifiers.iter().enumerate() {
            self.comma(i);
            match spec {
                ImportSpecifier::Namespace(local) => { self.put("* as "); self.ident(local); }
                ImportSpecifier::Default(local) => self.ident(local),
                ImportSpecifier::Named { imported, local } => {
                    if !named { self.put("{ "); named = true; }
                    if imported != local { self.module_name(imported); self.put(" as "); }
                    self.ident(local);
                }
            }
        }
        if named { self.put(" }"); }
        if !d.specifiers.is_empty() { self.put(" from "); }
        self.module_source(d.source,d.span);
    }
    fn export(&mut self, d: &ExportDecl<'_>, span: Span) {
        match d {
            ExportDecl::Named { decl: Some(s), .. } if matches!(s, Stmt::EnumDecl { .. } | Stmt::NamespaceDecl { .. }) => self.ts_object(s,true),
            ExportDecl::Named { decl: Some(s), .. } => { self.put("export "); self.stmt(s); }
            ExportDecl::DefaultExpr(e) => { self.put("export default "); self.expr(e); self.put(";"); }
            ExportDecl::DefaultFunc(f) => { self.put("export default "); self.function(f.name,f.params,f.body,f.is_async,f.is_generator); }
            ExportDecl::DefaultClass(c) => { self.put("export default "); self.class(c.name,c.super_class,c.members); }
            ExportDecl::Declare(_) => (),
            ExportDecl::Named { specifiers, source, .. } => {
                self.put("export { "); let mut count = 0;
                for s in *specifiers {
                    if source.is_none() && !self.table.funcs[scope::MODULE].body_bindings.iter().any(|&id| self.table.bindings[id].name == s.local) { continue; }
                    self.comma(count); count += 1;
                    if source.is_none() { self.ident(s.local); } else { self.module_name(s.local); }
                    if s.local != s.exported { self.put(" as "); self.module_name(s.exported); }
                }
                self.put(" }"); if let Some(s) = source { self.put(" from "); self.module_source(s,span); } else { self.put(";"); }
            }
            ExportDecl::All { alias, source, .. } => {
                self.put("export *"); if let Some(n) = alias { self.put(" as "); self.module_name(n); } self.put(" from "); self.module_source(source,span);
            }
        }
    }
    // Merge declarations by resolved binding, not by name. A namespace can extend a class,
    // function, enum, or an earlier namespace; only a freshly introduced object needs a var.
    fn ts_object(&mut self, stmt: &Stmt<'_>, export: bool) {
        let (Stmt::EnumDecl { name, span, .. } | Stmt::NamespaceDecl { name, span, .. }) = stmt else { unreachable!() };
        let id = self.table.decls.at(span.start);
        if self.objects.insert(id) && matches!(self.table.bindings[id].kind, BindKind::Enum | BindKind::Namespace) {
            self.put("var "); self.declaration(name, *span); self.put(";\n");
        }
        if export && self.exported_objects.insert(id) { self.put("export { "); self.put(name); self.put(" };\n"); }
        self.put("(function (");
        match stmt {
            Stmt::EnumDecl { members, .. } => {
                self.object_param(id); self.put(") {\n"); let mut previous = None;
                for (i,m) in members.iter().enumerate() {
                    let known = self.table.enum_values.get(&span.start).and_then(|v| v[i].as_ref());
                    let reverse = !matches!(known, Some(EnumValue::Str(_)));
                    if reverse { self.object_param(id); self.put("["); }
                    self.object_param(id); self.key_access(m.name); self.put(" = ");
                    if let Some(init) = &m.init { self.expr(init); }
                    else if let Some(EnumValue::Num(n)) = known { self.number(*n); }
                    else if let Some(prev) = previous { self.object_param(id); self.key_access(prev); self.put(" + 1"); }
                    else { self.put("0"); }
                    if reverse { self.put("] = "); self.string(m.name); } self.put(";\n"); previous = Some(m.name);
                }
            }
            Stmt::NamespaceDecl { body, .. } => {
                let param = self.table.funcs[self.table.func_of.at(span.start)].params[0];
                self.object_param(param); self.put(") {\n");
                // Exported functions are callable before their declaration.
                for s in *body {
                    if let Stmt::Export(ExportDecl::Named { decl: Some(Stmt::FuncDecl(f)), .. }, _) = s {
                        self.object_param(param); self.key_access(f.name); self.put(" = "); self.put(f.name); self.put(";\n");
                    }
                }
                for s in *body {
                    match s {
                        Stmt::Export(ExportDecl::Named { decl: Some(d), .. },_) => match d {
                            Stmt::VarDecl { decls, .. } => {
                                // Emit members in declarator order, so later initializers and
                                // destructuring defaults observe earlier namespace writes.
                                for decl in *decls {
                                    if let Some(init) = &decl.init {
                                        self.put("("); self.pattern(&decl.pat, true); self.put(" = "); self.expr(init); self.put(");\n");
                                    }
                                }
                            }
                            Stmt::FuncDecl(_) => self.stmt(d),
                            _ => {
                                self.stmt(d);
                                let n = match d {
                                    Stmt::ClassDecl(c) => c.name,
                                    Stmt::EnumDecl { name, .. } | Stmt::NamespaceDecl { name, .. } => name,
                                    _ => unreachable!("namespace export is a declaration"),
                                };
                                self.put("\n"); self.object_param(param); self.key_access(n); self.put(" = "); self.put(n); self.put(";");
                            }
                        },
                        Stmt::Export(ExportDecl::Declare(_),_) => (), _ => self.stmt(s),
                    } self.put("\n");
                }
            }
            _ => unreachable!(),
        }
        self.put("})("); self.declaration(name, *span); self.put(" ||= ");
        if let Some(owner) = self.table.bindings[id].ns_mirror { self.object_param(owner); self.key_access(name); self.put(" ||= "); }
        self.put("{});");
    }
}
