//! The `ast` / `ast-pos` writer: every node and field in ASDL order.

use std::fmt::{self, Display};

use super::{Out, Positions, Quoted};
use crate::ast::{
    Alias, Arg, ArgumentsId, Ast, Comprehension, ConstId, Constant, ConstantKind, ExceptHandler,
    Expr, ExprId, Keyword, List, ListItem, MatchCase, Mod, Name, Pattern, PatternId, Singleton,
    Stmt, StmtId, TypeParam, WithItem,
};
use crate::token::Span;

pub fn write(ast: &Ast, positions: Positions) -> String {
    let mut writer = TreeWriter {
        ast,
        positions,
        out: Out::default(),
    };
    writer.module(ast.root());
    writer.out.text
}

/// What precedes a node's type or a scalar on its line.
#[derive(Clone, Copy)]
enum Label<'f> {
    /// The root node: nothing.
    Root,
    /// `field: `
    Field(&'f str),
    /// `field[index]: `
    Item(&'f str, usize),
}

impl Display for Label<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Root => Ok(()),
            Self::Field(field) => write!(f, "{field}: "),
            Self::Item(field, index) => write!(f, "{field}[{index}]: "),
        }
    }
}

/// Constant value encoding: `int 1`, `float 0x…`, `str "…"`, `True`, …
struct ConstText<'a>(Constant<'a>);

impl Display for ConstText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Constant::None => f.write_str("None"),
            Constant::Bool(true) => f.write_str("True"),
            Constant::Bool(false) => f.write_str("False"),
            Constant::Ellipsis => f.write_str("Ellipsis"),
            Constant::Int(value) => write!(f, "int {value}"),
            Constant::Float(value) => write!(f, "float {:#018x}", value.to_bits()),
            Constant::Complex(imag) => write!(f, "complex {:#018x}", imag.to_bits()),
            Constant::Str(text) => write!(f, "str {}", Quoted::Str(text)),
            Constant::Bytes(bytes) => write!(f, "bytes {}", Quoted::Bytes(bytes)),
        }
    }
}

struct TreeWriter<'a> {
    ast: &'a Ast,
    positions: Positions,
    out: Out,
}

impl<'a> TreeWriter<'a> {
    // ── line primitives ─────────────────────────────────────────────────────

    fn head(&mut self, depth: usize, label: Label<'_>, node: &str, span: Option<Span>) {
        match (self.positions, span) {
            (Positions::Shown, Some(span)) => {
                let (start, end) = self.ast.positions(span);
                self.out.line(
                    depth,
                    format_args!(
                        "{label}{node} @{}:{}-{}:{}",
                        start.line, start.col, end.line, end.col
                    ),
                );
            }
            _ => self.out.line(depth, format_args!("{label}{node}")),
        }
    }

    fn scalar(&mut self, depth: usize, label: Label<'_>, value: impl Display) {
        self.out.line(depth, format_args!("{label}{value}"));
    }

    fn none(&mut self, depth: usize, field: &str) {
        self.scalar(depth, Label::Field(field), "None");
    }

    fn list<T: ListItem>(
        &mut self,
        depth: usize,
        field: &str,
        list: List<T>,
        each: fn(&mut Self, usize, Label<'_>, T),
    ) {
        let ast: &'a Ast = self.ast;
        let items = &ast[list];
        if items.is_empty() {
            self.scalar(depth, Label::Field(field), "[]");
        }
        for (index, &item) in items.iter().enumerate() {
            each(self, depth, Label::Item(field, index), item);
        }
    }

    // ── field values ────────────────────────────────────────────────────────

    fn name(&mut self, depth: usize, label: Label<'_>, name: Name) {
        let ast = self.ast;
        self.scalar(depth, label, Quoted::text(&ast[name]));
    }

    fn opt_name(&mut self, depth: usize, field: &str, name: Option<Name>) {
        match name {
            Some(name) => self.name(depth, Label::Field(field), name),
            None => self.none(depth, field),
        }
    }

    fn names(&mut self, depth: usize, field: &str, names: List<Name>) {
        self.list(depth, field, names, Self::name);
    }

    fn opt_expr(&mut self, depth: usize, field: &str, expr: Option<ExprId>) {
        match expr {
            Some(expr) => self.expr(depth, Label::Field(field), expr),
            None => self.none(depth, field),
        }
    }

    fn exprs(&mut self, depth: usize, field: &str, exprs: List<ExprId>) {
        self.list(depth, field, exprs, Self::expr);
    }

    fn opt_exprs(&mut self, depth: usize, field: &str, exprs: List<Option<ExprId>>) {
        self.list(
            depth,
            field,
            exprs,
            |writer, depth, label, expr| match expr {
                Some(expr) => writer.expr(depth, label, expr),
                None => writer.scalar(depth, label, "None"),
            },
        );
    }

    fn stmts(&mut self, depth: usize, field: &str, stmts: List<StmtId>) {
        self.list(depth, field, stmts, Self::stmt);
    }

    fn patterns(&mut self, depth: usize, field: &str, patterns: List<PatternId>) {
        self.list(depth, field, patterns, Self::pattern);
    }

    fn type_params(&mut self, depth: usize, params: List<TypeParam>) {
        self.list(depth, "type_params", params, Self::type_param);
    }

    fn keywords(&mut self, depth: usize, keywords: List<Keyword>) {
        self.list(depth, "keywords", keywords, Self::keyword);
    }

    fn constant(&mut self, depth: usize, field: &str, value: ConstId) {
        let ast = self.ast;
        self.scalar(depth, Label::Field(field), ConstText(ast.constant(value)));
    }

    // ── nodes ───────────────────────────────────────────────────────────────

    fn module(&mut self, root: Mod) {
        match root {
            Mod::Module { body } => {
                self.head(0, Label::Root, "Module", None);
                self.stmts(1, "body", body);
                self.scalar(1, Label::Field("type_ignores"), "[]");
            }
            Mod::Interactive { body } => {
                self.head(0, Label::Root, "Interactive", None);
                self.stmts(1, "body", body);
            }
            Mod::Expression { body } => {
                self.head(0, Label::Root, "Expression", None);
                self.expr(1, Label::Field("body"), body);
            }
            Mod::FunctionType { argtypes, returns } => {
                self.head(0, Label::Root, "FunctionType", None);
                self.exprs(1, "argtypes", argtypes);
                self.expr(1, Label::Field("returns"), returns);
            }
        }
    }

    fn stmt(&mut self, depth: usize, label: Label<'_>, id: StmtId) {
        let ast = self.ast;
        let span = Some(ast.span(id));
        let d = depth + 1;
        match ast[id] {
            Stmt::FunctionDef {
                name,
                args,
                body,
                decorator_list,
                returns,
                type_params,
            } => {
                self.head(depth, label, "FunctionDef", span);
                self.function_fields(d, name, args, body, decorator_list, returns, type_params);
            }
            Stmt::AsyncFunctionDef {
                name,
                args,
                body,
                decorator_list,
                returns,
                type_params,
            } => {
                self.head(depth, label, "AsyncFunctionDef", span);
                self.function_fields(d, name, args, body, decorator_list, returns, type_params);
            }
            Stmt::ClassDef {
                name,
                bases,
                keywords,
                body,
                decorator_list,
                type_params,
            } => {
                self.head(depth, label, "ClassDef", span);
                self.name(d, Label::Field("name"), name);
                self.exprs(d, "bases", bases);
                self.keywords(d, keywords);
                self.stmts(d, "body", body);
                self.exprs(d, "decorator_list", decorator_list);
                self.type_params(d, type_params);
            }
            Stmt::Return { value } => {
                self.head(depth, label, "Return", span);
                self.opt_expr(d, "value", value);
            }
            Stmt::Delete { targets } => {
                self.head(depth, label, "Delete", span);
                self.exprs(d, "targets", targets);
            }
            Stmt::Assign { targets, value } => {
                self.head(depth, label, "Assign", span);
                self.exprs(d, "targets", targets);
                self.expr(d, Label::Field("value"), value);
                self.none(d, "type_comment");
            }
            Stmt::TypeAlias {
                name,
                type_params,
                value,
            } => {
                self.head(depth, label, "TypeAlias", span);
                self.expr(d, Label::Field("name"), name);
                self.type_params(d, type_params);
                self.expr(d, Label::Field("value"), value);
            }
            Stmt::AugAssign { target, op, value } => {
                self.head(depth, label, "AugAssign", span);
                self.expr(d, Label::Field("target"), target);
                self.scalar(d, Label::Field("op"), op.name());
                self.expr(d, Label::Field("value"), value);
            }
            Stmt::AnnAssign {
                target,
                annotation,
                value,
                simple,
            } => {
                self.head(depth, label, "AnnAssign", span);
                self.expr(d, Label::Field("target"), target);
                self.expr(d, Label::Field("annotation"), annotation);
                self.opt_expr(d, "value", value);
                self.scalar(d, Label::Field("simple"), u8::from(simple));
            }
            Stmt::For {
                target,
                iter,
                body,
                orelse,
            } => {
                self.head(depth, label, "For", span);
                self.for_fields(d, target, iter, body, orelse);
            }
            Stmt::AsyncFor {
                target,
                iter,
                body,
                orelse,
            } => {
                self.head(depth, label, "AsyncFor", span);
                self.for_fields(d, target, iter, body, orelse);
            }
            Stmt::While { test, body, orelse } => {
                self.head(depth, label, "While", span);
                self.expr(d, Label::Field("test"), test);
                self.stmts(d, "body", body);
                self.stmts(d, "orelse", orelse);
            }
            Stmt::If { test, body, orelse } => {
                self.head(depth, label, "If", span);
                self.expr(d, Label::Field("test"), test);
                self.stmts(d, "body", body);
                self.stmts(d, "orelse", orelse);
            }
            Stmt::With { items, body } => {
                self.head(depth, label, "With", span);
                self.with_fields(d, items, body);
            }
            Stmt::AsyncWith { items, body } => {
                self.head(depth, label, "AsyncWith", span);
                self.with_fields(d, items, body);
            }
            Stmt::Match { subject, cases } => {
                self.head(depth, label, "Match", span);
                self.expr(d, Label::Field("subject"), subject);
                self.list(d, "cases", cases, Self::match_case);
            }
            Stmt::Raise { exc, cause } => {
                self.head(depth, label, "Raise", span);
                self.opt_expr(d, "exc", exc);
                self.opt_expr(d, "cause", cause);
            }
            Stmt::Try {
                body,
                handlers,
                orelse,
                finalbody,
            } => {
                self.head(depth, label, "Try", span);
                self.try_fields(d, body, handlers, orelse, finalbody);
            }
            Stmt::TryStar {
                body,
                handlers,
                orelse,
                finalbody,
            } => {
                self.head(depth, label, "TryStar", span);
                self.try_fields(d, body, handlers, orelse, finalbody);
            }
            Stmt::Assert { test, msg } => {
                self.head(depth, label, "Assert", span);
                self.expr(d, Label::Field("test"), test);
                self.opt_expr(d, "msg", msg);
            }
            Stmt::Import { names, is_lazy } => {
                self.head(depth, label, "Import", span);
                self.list(d, "names", names, Self::alias);
                self.scalar(d, Label::Field("is_lazy"), u8::from(is_lazy));
            }
            Stmt::ImportFrom {
                module,
                names,
                level,
                is_lazy,
            } => {
                self.head(depth, label, "ImportFrom", span);
                self.opt_name(d, "module", module);
                self.list(d, "names", names, Self::alias);
                self.scalar(d, Label::Field("level"), level);
                self.scalar(d, Label::Field("is_lazy"), u8::from(is_lazy));
            }
            Stmt::Global { names } => {
                self.head(depth, label, "Global", span);
                self.names(d, "names", names);
            }
            Stmt::Nonlocal { names } => {
                self.head(depth, label, "Nonlocal", span);
                self.names(d, "names", names);
            }
            Stmt::Expr { value } => {
                self.head(depth, label, "Expr", span);
                self.expr(d, Label::Field("value"), value);
            }
            Stmt::Pass => self.head(depth, label, "Pass", span),
            Stmt::Break => self.head(depth, label, "Break", span),
            Stmt::Continue => self.head(depth, label, "Continue", span),
        }
    }

    fn function_fields(
        &mut self,
        d: usize,
        name: Name,
        args: ArgumentsId,
        body: List<StmtId>,
        decorator_list: List<ExprId>,
        returns: Option<ExprId>,
        type_params: List<TypeParam>,
    ) {
        self.name(d, Label::Field("name"), name);
        self.arguments(d, Label::Field("args"), args);
        self.stmts(d, "body", body);
        self.exprs(d, "decorator_list", decorator_list);
        self.opt_expr(d, "returns", returns);
        self.none(d, "type_comment");
        self.type_params(d, type_params);
    }

    fn for_fields(
        &mut self,
        d: usize,
        target: ExprId,
        iter: ExprId,
        body: List<StmtId>,
        orelse: List<StmtId>,
    ) {
        self.expr(d, Label::Field("target"), target);
        self.expr(d, Label::Field("iter"), iter);
        self.stmts(d, "body", body);
        self.stmts(d, "orelse", orelse);
        self.none(d, "type_comment");
    }

    fn with_fields(&mut self, d: usize, items: List<WithItem>, body: List<StmtId>) {
        self.list(d, "items", items, Self::with_item);
        self.stmts(d, "body", body);
        self.none(d, "type_comment");
    }

    fn try_fields(
        &mut self,
        d: usize,
        body: List<StmtId>,
        handlers: List<ExceptHandler>,
        orelse: List<StmtId>,
        finalbody: List<StmtId>,
    ) {
        self.stmts(d, "body", body);
        self.list(d, "handlers", handlers, Self::handler);
        self.stmts(d, "orelse", orelse);
        self.stmts(d, "finalbody", finalbody);
    }

    fn expr(&mut self, depth: usize, label: Label<'_>, id: ExprId) {
        let ast = self.ast;
        let span = Some(ast.span(id));
        let d = depth + 1;
        match ast[id] {
            Expr::BoolOp { op, values } => {
                self.head(depth, label, "BoolOp", span);
                self.scalar(d, Label::Field("op"), op.name());
                self.exprs(d, "values", values);
            }
            Expr::NamedExpr { target, value } => {
                self.head(depth, label, "NamedExpr", span);
                self.expr(d, Label::Field("target"), target);
                self.expr(d, Label::Field("value"), value);
            }
            Expr::BinOp { left, op, right } => {
                self.head(depth, label, "BinOp", span);
                self.expr(d, Label::Field("left"), left);
                self.scalar(d, Label::Field("op"), op.name());
                self.expr(d, Label::Field("right"), right);
            }
            Expr::UnaryOp { op, operand } => {
                self.head(depth, label, "UnaryOp", span);
                self.scalar(d, Label::Field("op"), op.name());
                self.expr(d, Label::Field("operand"), operand);
            }
            Expr::Lambda { args, body } => {
                self.head(depth, label, "Lambda", span);
                self.arguments(d, Label::Field("args"), args);
                self.expr(d, Label::Field("body"), body);
            }
            Expr::IfExp { test, body, orelse } => {
                self.head(depth, label, "IfExp", span);
                self.expr(d, Label::Field("test"), test);
                self.expr(d, Label::Field("body"), body);
                self.expr(d, Label::Field("orelse"), orelse);
            }
            Expr::Dict { keys, values } => {
                self.head(depth, label, "Dict", span);
                self.opt_exprs(d, "keys", keys);
                self.exprs(d, "values", values);
            }
            Expr::Set { elts } => {
                self.head(depth, label, "Set", span);
                self.exprs(d, "elts", elts);
            }
            Expr::ListComp { elt, generators } => {
                self.head(depth, label, "ListComp", span);
                self.comprehension_fields(d, elt, generators);
            }
            Expr::SetComp { elt, generators } => {
                self.head(depth, label, "SetComp", span);
                self.comprehension_fields(d, elt, generators);
            }
            Expr::DictComp {
                key,
                value,
                generators,
            } => {
                self.head(depth, label, "DictComp", span);
                self.expr(d, Label::Field("key"), key);
                self.opt_expr(d, "value", value);
                self.list(d, "generators", generators, Self::comprehension);
            }
            Expr::GeneratorExp { elt, generators } => {
                self.head(depth, label, "GeneratorExp", span);
                self.comprehension_fields(d, elt, generators);
            }
            Expr::Await { value } => {
                self.head(depth, label, "Await", span);
                self.expr(d, Label::Field("value"), value);
            }
            Expr::Yield { value } => {
                self.head(depth, label, "Yield", span);
                self.opt_expr(d, "value", value);
            }
            Expr::YieldFrom { value } => {
                self.head(depth, label, "YieldFrom", span);
                self.expr(d, Label::Field("value"), value);
            }
            Expr::Compare {
                left,
                ops,
                comparators,
            } => {
                self.head(depth, label, "Compare", span);
                self.expr(d, Label::Field("left"), left);
                self.list(d, "ops", ops, |writer, depth, label, op| {
                    writer.scalar(depth, label, op.name());
                });
                self.exprs(d, "comparators", comparators);
            }
            Expr::Call {
                func,
                args,
                keywords,
            } => {
                self.head(depth, label, "Call", span);
                self.expr(d, Label::Field("func"), func);
                self.exprs(d, "args", args);
                self.keywords(d, keywords);
            }
            Expr::FormattedValue {
                value,
                conversion,
                format_spec,
            } => {
                self.head(depth, label, "FormattedValue", span);
                self.expr(d, Label::Field("value"), value);
                self.scalar(d, Label::Field("conversion"), conversion.code());
                self.opt_expr(d, "format_spec", format_spec);
            }
            Expr::Interpolation {
                value,
                str: source,
                conversion,
                format_spec,
            } => {
                self.head(depth, label, "Interpolation", span);
                self.expr(d, Label::Field("value"), value);
                match ast.constant(source) {
                    Constant::Str(text) => self.scalar(d, Label::Field("str"), Quoted::Str(text)),
                    other => panic!("Interpolation.str must be a str constant, found {other:?}"),
                }
                self.scalar(d, Label::Field("conversion"), conversion.code());
                self.opt_expr(d, "format_spec", format_spec);
            }
            Expr::JoinedStr { values } => {
                self.head(depth, label, "JoinedStr", span);
                self.exprs(d, "values", values);
            }
            Expr::TemplateStr { values } => {
                self.head(depth, label, "TemplateStr", span);
                self.exprs(d, "values", values);
            }
            Expr::Constant { value, kind } => {
                self.head(depth, label, "Constant", span);
                self.constant(d, "value", value);
                match kind {
                    ConstantKind::Plain => self.none(d, "kind"),
                    ConstantKind::U => self.scalar(d, Label::Field("kind"), Quoted::text("u")),
                }
            }
            Expr::Attribute { value, attr, ctx } => {
                self.head(depth, label, "Attribute", span);
                self.expr(d, Label::Field("value"), value);
                self.name(d, Label::Field("attr"), attr);
                self.scalar(d, Label::Field("ctx"), ctx.name());
            }
            Expr::Subscript { value, slice, ctx } => {
                self.head(depth, label, "Subscript", span);
                self.expr(d, Label::Field("value"), value);
                self.expr(d, Label::Field("slice"), slice);
                self.scalar(d, Label::Field("ctx"), ctx.name());
            }
            Expr::Starred { value, ctx } => {
                self.head(depth, label, "Starred", span);
                self.expr(d, Label::Field("value"), value);
                self.scalar(d, Label::Field("ctx"), ctx.name());
            }
            Expr::Name { id, ctx } => {
                self.head(depth, label, "Name", span);
                self.name(d, Label::Field("id"), id);
                self.scalar(d, Label::Field("ctx"), ctx.name());
            }
            Expr::List { elts, ctx } => {
                self.head(depth, label, "List", span);
                self.exprs(d, "elts", elts);
                self.scalar(d, Label::Field("ctx"), ctx.name());
            }
            Expr::Tuple { elts, ctx } => {
                self.head(depth, label, "Tuple", span);
                self.exprs(d, "elts", elts);
                self.scalar(d, Label::Field("ctx"), ctx.name());
            }
            Expr::Slice { lower, upper, step } => {
                self.head(depth, label, "Slice", span);
                self.opt_expr(d, "lower", lower);
                self.opt_expr(d, "upper", upper);
                self.opt_expr(d, "step", step);
            }
        }
    }

    fn comprehension_fields(&mut self, d: usize, elt: ExprId, generators: List<Comprehension>) {
        self.expr(d, Label::Field("elt"), elt);
        self.list(d, "generators", generators, Self::comprehension);
    }

    fn pattern(&mut self, depth: usize, label: Label<'_>, id: PatternId) {
        let ast = self.ast;
        let span = Some(ast.span(id));
        let d = depth + 1;
        match ast[id] {
            Pattern::MatchValue { value } => {
                self.head(depth, label, "MatchValue", span);
                self.expr(d, Label::Field("value"), value);
            }
            Pattern::MatchSingleton { value } => {
                self.head(depth, label, "MatchSingleton", span);
                let text = match value {
                    Singleton::None => "None",
                    Singleton::True => "True",
                    Singleton::False => "False",
                };
                self.scalar(d, Label::Field("value"), text);
            }
            Pattern::MatchSequence { patterns } => {
                self.head(depth, label, "MatchSequence", span);
                self.patterns(d, "patterns", patterns);
            }
            Pattern::MatchMapping {
                keys,
                patterns,
                rest,
            } => {
                self.head(depth, label, "MatchMapping", span);
                self.exprs(d, "keys", keys);
                self.patterns(d, "patterns", patterns);
                self.opt_name(d, "rest", rest);
            }
            Pattern::MatchClass {
                cls,
                patterns,
                kwd_attrs,
                kwd_patterns,
            } => {
                self.head(depth, label, "MatchClass", span);
                self.expr(d, Label::Field("cls"), cls);
                self.patterns(d, "patterns", patterns);
                self.names(d, "kwd_attrs", kwd_attrs);
                self.patterns(d, "kwd_patterns", kwd_patterns);
            }
            Pattern::MatchStar { name } => {
                self.head(depth, label, "MatchStar", span);
                self.opt_name(d, "name", name);
            }
            Pattern::MatchAs { pattern, name } => {
                self.head(depth, label, "MatchAs", span);
                match pattern {
                    Some(pattern) => self.pattern(d, Label::Field("pattern"), pattern),
                    None => self.none(d, "pattern"),
                }
                self.opt_name(d, "name", name);
            }
            Pattern::MatchOr { patterns } => {
                self.head(depth, label, "MatchOr", span);
                self.patterns(d, "patterns", patterns);
            }
        }
    }

    fn arguments(&mut self, depth: usize, label: Label<'_>, id: ArgumentsId) {
        let ast = self.ast;
        let args = ast[id];
        let d = depth + 1;
        self.head(depth, label, "arguments", None);
        self.list(d, "posonlyargs", args.posonlyargs, Self::arg);
        self.list(d, "args", args.args, Self::arg);
        self.opt_arg(d, "vararg", args.vararg);
        self.list(d, "kwonlyargs", args.kwonlyargs, Self::arg);
        self.opt_exprs(d, "kw_defaults", args.kw_defaults);
        self.opt_arg(d, "kwarg", args.kwarg);
        self.exprs(d, "defaults", args.defaults);
    }

    fn opt_arg(&mut self, depth: usize, field: &str, arg: Option<Arg>) {
        match arg {
            Some(arg) => self.arg(depth, Label::Field(field), arg),
            None => self.none(depth, field),
        }
    }

    fn arg(&mut self, depth: usize, label: Label<'_>, arg: Arg) {
        let d = depth + 1;
        self.head(depth, label, "arg", Some(arg.span));
        self.name(d, Label::Field("arg"), arg.arg);
        self.opt_expr(d, "annotation", arg.annotation);
        self.none(d, "type_comment");
    }

    fn keyword(&mut self, depth: usize, label: Label<'_>, keyword: Keyword) {
        let d = depth + 1;
        self.head(depth, label, "keyword", Some(keyword.span));
        self.opt_name(d, "arg", keyword.arg);
        self.expr(d, Label::Field("value"), keyword.value);
    }

    fn alias(&mut self, depth: usize, label: Label<'_>, alias: Alias) {
        let d = depth + 1;
        self.head(depth, label, "alias", Some(alias.span));
        self.name(d, Label::Field("name"), alias.name);
        self.opt_name(d, "asname", alias.asname);
    }

    fn with_item(&mut self, depth: usize, label: Label<'_>, item: WithItem) {
        let d = depth + 1;
        self.head(depth, label, "withitem", None);
        self.expr(d, Label::Field("context_expr"), item.context_expr);
        self.opt_expr(d, "optional_vars", item.optional_vars);
    }

    fn match_case(&mut self, depth: usize, label: Label<'_>, case: MatchCase) {
        let d = depth + 1;
        self.head(depth, label, "match_case", None);
        self.pattern(d, Label::Field("pattern"), case.pattern);
        self.opt_expr(d, "guard", case.guard);
        self.stmts(d, "body", case.body);
    }

    fn comprehension(&mut self, depth: usize, label: Label<'_>, comprehension: Comprehension) {
        let d = depth + 1;
        self.head(depth, label, "comprehension", None);
        self.expr(d, Label::Field("target"), comprehension.target);
        self.expr(d, Label::Field("iter"), comprehension.iter);
        self.exprs(d, "ifs", comprehension.ifs);
        self.scalar(
            d,
            Label::Field("is_async"),
            u8::from(comprehension.is_async),
        );
    }

    fn handler(&mut self, depth: usize, label: Label<'_>, handler: ExceptHandler) {
        let d = depth + 1;
        self.head(depth, label, "ExceptHandler", Some(handler.span));
        self.opt_expr(d, "type", handler.type_);
        self.opt_name(d, "name", handler.name);
        self.stmts(d, "body", handler.body);
    }

    fn type_param(&mut self, depth: usize, label: Label<'_>, param: TypeParam) {
        let d = depth + 1;
        match param {
            TypeParam::TypeVar {
                name,
                bound,
                default_value,
                span,
            } => {
                self.head(depth, label, "TypeVar", Some(span));
                self.name(d, Label::Field("name"), name);
                self.opt_expr(d, "bound", bound);
                self.opt_expr(d, "default_value", default_value);
            }
            TypeParam::ParamSpec {
                name,
                default_value,
                span,
            } => {
                self.head(depth, label, "ParamSpec", Some(span));
                self.name(d, Label::Field("name"), name);
                self.opt_expr(d, "default_value", default_value);
            }
            TypeParam::TypeVarTuple {
                name,
                default_value,
                span,
            } => {
                self.head(depth, label, "TypeVarTuple", Some(span));
                self.name(d, Label::Field("name"), name);
                self.opt_expr(d, "default_value", default_value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{Arguments, CmpOp, Conversion, ExprContext, PyStr};

    /// `x = f'{y!r}' if a < 1 else None` built by hand, dumped with positions.
    #[test]
    fn writes_every_field_in_asdl_order() {
        let src = "x = f'{y!r}' if a < 1 else None\n";
        let mut ast = Ast::new(src);
        let (x, y, a) = (ast.intern("x"), ast.intern("y"), ast.intern("a"));
        let target = ast.new_expr(
            Expr::Name {
                id: x,
                ctx: ExprContext::Store,
            },
            Span::new(0, 1),
        );
        let y = ast.new_expr(
            Expr::Name {
                id: y,
                ctx: ExprContext::Load,
            },
            Span::new(7, 8),
        );
        let field = ast.new_expr(
            Expr::FormattedValue {
                value: y,
                conversion: Conversion::Repr,
                format_spec: None,
            },
            Span::new(6, 11),
        );
        let values = ast.list(&[field]);
        let fstring = ast.new_expr(Expr::JoinedStr { values }, Span::new(4, 12));
        let a = ast.new_expr(
            Expr::Name {
                id: a,
                ctx: ExprContext::Load,
            },
            Span::new(16, 17),
        );
        let one = ast.const_int(1);
        let one = ast.new_expr(
            Expr::Constant {
                value: one,
                kind: ConstantKind::Plain,
            },
            Span::new(20, 21),
        );
        let ops = ast.list(&[CmpOp::Lt]);
        let comparators = ast.list(&[one]);
        let test = ast.new_expr(
            Expr::Compare {
                left: a,
                ops,
                comparators,
            },
            Span::new(16, 21),
        );
        let none = ast.new_expr(
            Expr::Constant {
                value: ConstId::NONE,
                kind: ConstantKind::Plain,
            },
            Span::new(27, 31),
        );
        let value = ast.new_expr(
            Expr::IfExp {
                test,
                body: fstring,
                orelse: none,
            },
            Span::new(4, 31),
        );
        let targets = ast.list(&[target]);
        let assign = ast.new_stmt(Stmt::Assign { targets, value }, Span::new(0, 31));
        let body = ast.list(&[assign]);
        ast.set_root(Mod::Module { body });

        let expected = "\
Module
  body[0]: Assign @1:0-1:31
    targets[0]: Name @1:0-1:1
      id: \"x\"
      ctx: Store
    value: IfExp @1:4-1:31
      test: Compare @1:16-1:21
        left: Name @1:16-1:17
          id: \"a\"
          ctx: Load
        ops[0]: Lt
        comparators[0]: Constant @1:20-1:21
          value: int 1
          kind: None
      body: JoinedStr @1:4-1:12
        values[0]: FormattedValue @1:6-1:11
          value: Name @1:7-1:8
            id: \"y\"
            ctx: Load
          conversion: 114
          format_spec: None
      orelse: Constant @1:27-1:31
        value: None
        kind: None
    type_comment: None
  type_ignores: []
";
        assert_eq!(write(&ast, Positions::Shown), expected);
        let without: String = expected
            .lines()
            .map(|line| line.split(" @").next().unwrap_or(line).to_owned() + "\n")
            .collect();
        assert_eq!(write(&ast, Positions::Hidden), without);
    }

    #[test]
    fn writes_lambda_arguments_and_constants() {
        let mut ast = Ast::new("lambda: (1.5, 2j, b'A\\\\', 'x\"y', ..., True)\n");
        let args = ast.new_arguments(Arguments::EMPTY);
        let items = [
            ast.const_float(1.5),
            ast.const_complex(2.0),
            ast.const_bytes(b"A\\"),
            ast.const_str(PyStr::new("x\"y")),
            ConstId::ELLIPSIS,
            ConstId::TRUE,
        ];
        let mut elts = Vec::new();
        for value in items {
            elts.push(ast.new_expr(
                Expr::Constant {
                    value,
                    kind: ConstantKind::Plain,
                },
                Span::empty(0),
            ));
        }
        let elts = ast.list(&elts);
        let body = ast.new_expr(
            Expr::Tuple {
                elts,
                ctx: ExprContext::Load,
            },
            Span::empty(0),
        );
        let lambda = ast.new_expr(Expr::Lambda { args, body }, Span::empty(0));
        ast.set_root(Mod::Expression { body: lambda });
        let expected = "\
Expression
  body: Lambda
    args: arguments
      posonlyargs: []
      args: []
      vararg: None
      kwonlyargs: []
      kw_defaults: []
      kwarg: None
      defaults: []
    body: Tuple
      elts[0]: Constant
        value: float 0x3ff8000000000000
        kind: None
      elts[1]: Constant
        value: complex 0x4000000000000000
        kind: None
      elts[2]: Constant
        value: bytes \"A\\\\\"
        kind: None
      elts[3]: Constant
        value: str \"x\\\"y\"
        kind: None
      elts[4]: Constant
        value: Ellipsis
        kind: None
      elts[5]: Constant
        value: True
        kind: None
      ctx: Load
";
        assert_eq!(write(&ast, Positions::Hidden), expected);
    }
}
