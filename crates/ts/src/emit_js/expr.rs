use std::fmt::Write;

use super::Printer;
use crate::ast::*;

impl Printer<'_> {
    fn args(&mut self, args: &[CallArg<'_>]) {
        self.put("(");
        for (i, a) in args.iter().enumerate() {
            self.comma(i);
            match a { CallArg::Expr(e) => self.expr(e), CallArg::Spread(e) => { self.put("..."); self.expr(e); } }
        }
        self.put(")");
    }
    fn infix(&mut self, left: &Expr<'_>, op: &str, right: &Expr<'_>) {
        self.put("("); self.expr(left); self.put(" "); self.put(op); self.put(" "); self.expr(right); self.put(")");
    }
    fn literal(&mut self, s: Literal<'_>) {
        if let Some(s) = s.as_str() { self.string(s); } else {
            self.put("\"");
            for cp in s.to_py_string().as_py_str().code_points() {
                if cp <= 0xffff { write!(self.out, "\\u{cp:04x}").unwrap(); }
                else { self.out.push(char::from_u32(cp).expect("astral scalar")); }
            }
            self.put("\"");
        }
    }
    // Group operators rather than depending on the original spelling. Never group a
    // member/call spine until its OptionalChain boundary: a?.b.c is not (a?.b).c.
    pub(super) fn expr(&mut self, expr: &Expr<'_>) {
        if self.link_define(expr) { return; }
        match expr {
            Expr::Null(_) => self.put("null"), Expr::Undefined(_) => self.put("undefined"),
            Expr::Bool(b,_) => self.put(if *b { "true" } else { "false" }),
            Expr::Int(n,_) => write!(self.out, "{n}").unwrap(), Expr::Float(n,_) => self.number(*n),
            Expr::BigInt(n,_) => { self.put(n); self.put("n"); }
            Expr::Str(s,_) => self.literal(*s), Expr::Ident(s,span) => self.reference(s,*span),
            Expr::This(_) => self.put("this"), Expr::Super(_) => self.put("super"),
            Expr::Regex { pattern, flags, .. } => { self.put("/"); self.put(pattern); self.put("/"); self.put(flags); }
            Expr::Array(elems,_) => {
                self.put("["); for (i, e) in elems.iter().enumerate() { self.comma(i); match e {
                    ArrayElem::Hole => (), ArrayElem::Expr(e) => self.expr(e),
                    ArrayElem::Spread(e) => { self.put("..."); self.expr(e); }
                } } if matches!(elems.last(), Some(ArrayElem::Hole)) { self.put(","); } self.put("]");
            }
            Expr::Object(props,_) => {
                self.put("({"); for (i,p) in props.iter().enumerate() { self.comma(i); match p {
                    ObjectProp::Spread(e,_) => { self.put("..."); self.expr(e); }
                    ObjectProp::KeyValue { key, value, .. } => {
                        if matches!(key, PropKey::Ident("__proto__")) && p.proto_setter_span().is_none() {
                            self.put("[\"__proto__\"]");
                        } else { self.key(key); }
                        self.put(": "); self.expr(value);
                    }
                    ObjectProp::Method { key, kind, is_async, is_generator, params, body, .. } =>
                        self.method(key,*kind,*is_async,*is_generator,params,body),
                } } self.put("})");
            }
            Expr::Template { quasis, exprs, tag, .. } => {
                if let Some(tag) = tag { self.expr(tag); } self.put("`");
                for (i, q) in quasis.iter().enumerate() { self.put(q.raw); if let Some(e) = exprs.get(i) {
                    self.put("${"); self.expr(e); self.put("}");
                } } self.put("`");
            }
            Expr::Unary { op, arg, .. } => {
                self.put("("); self.put(match op { UnaryOp::Plus => "+", UnaryOp::Minus => "-", UnaryOp::BitNot => "~",
                    UnaryOp::Not => "!", UnaryOp::Void => "void", UnaryOp::Typeof => "typeof", UnaryOp::Delete => "delete" });
                self.put(" "); self.expr(arg); self.put(")");
            }
            Expr::Update { op, arg, prefix, .. } => {
                let op = if *op == UpdateOp::Inc { "++" } else { "--" };
                if let Expr::Ident(name, span) = arg { self.link_write(name, *span); }
                else { self.link_write_expr(arg); }
                self.put("("); if *prefix { self.put(op); } self.expr(arg); if !*prefix { self.put(op); } self.put(")");
            }
            Expr::Binary { op, left, right, .. } => self.infix(left, binary(*op), right),
            Expr::Logical { op, left, right, .. } => self.infix(left, logical(*op), right),
            Expr::Conditional { test, consequent, alternate, .. } => {
                self.put("("); self.expr(test); self.put(" ? "); self.expr(consequent); self.put(" : "); self.expr(alternate); self.put(")");
            }
            Expr::Assign { op, left, right, .. } => {
                self.put("("); match left {
                    AssignTarget::Ident(n,pos) => { self.link_write(n,*pos); self.reference(n,*pos); }
                    AssignTarget::Member(e) => { self.link_write_expr(e); self.expr(e); }
                    AssignTarget::Pattern(p) => self.pattern(p,true),
                } self.put(" ");
                if let Some(op) = op.binary() { self.put(binary(op)); } else if let Some(op) = op.logical() { self.put(logical(op)); }
                self.put("= "); self.expr(right); self.put(")");
            }
            Expr::Member { object, prop, optional, .. } => {
                if matches!(object, Expr::Int(..) | Expr::Float(..)) { self.put("("); self.expr(object); self.put(")"); }
                else { self.expr(object); }
                if *optional { self.put("?."); }
                match prop {
                    MemberProp::Computed(e) => { self.put("["); self.expr(e); self.put("]"); }
                    MemberProp::Private(n) | MemberProp::Ident(n) => {
                        if !*optional { self.put("."); }
                        if matches!(prop, MemberProp::Private(_)) { self.put("#"); }
                        self.put(n);
                    }
                }
            }
            Expr::Call { callee, args, optional, .. } => {
                let init = self.super_init.filter(|_| matches!(callee, Expr::Super(_)));
                if init.is_some() { self.put("("); }
                if self.link_require(callee, args) {
                    if args.len() == 1 { return; }
                } else { self.expr(callee); }
                if *optional { self.put("?."); } self.args(args);
                if let Some(id) = init { self.put(", "); self.super_init_name(id); self.put("())"); }
            }
            Expr::New { callee, args, .. } => { self.put("new ("); self.expr(callee); self.put(")"); self.args(args); }
            Expr::FuncExpr(f) => { self.put("("); self.function(f.name,f.params,f.body,f.is_async,f.is_generator); self.put(")"); }
            Expr::Arrow { params, body, is_async, .. } => {
                self.put("("); self.arrow(params, body, *is_async); self.put(")");
            }
            Expr::ClassExpr(c) => { self.put("("); self.class(c.name,c.super_class,c.members); self.put(")"); }
            Expr::Sequence(exprs,_) => { self.put("("); for (i,e) in exprs.iter().enumerate() { self.comma(i); self.expr(e); } self.put(")"); }
            Expr::Await(e,_) => { self.put("(await "); self.expr(e); self.put(")"); }
            Expr::Yield { arg, delegate, .. } => { self.put(if *delegate { "(yield*" } else { "(yield" });
                if let Some(e) = arg { self.put(" "); self.expr(e); } self.put(")"); }
            Expr::OptionalChain(e,_) => { self.put("("); self.expr(e); self.put(")"); }
            Expr::NewTarget(_) => self.put("new.target"),
            Expr::ImportMeta(_) => { self.link_import_meta(); self.put("import.meta"); }
            Expr::ImportCall(source,opts,_) => {
                if self.link_dynamic(source, opts.is_none()) {
                    if opts.is_none() { return; }
                } else { self.put("import"); }
                self.put("("); self.expr(source); if let Some(opts) = opts {
                    self.put(", "); self.expr(opts); } self.put(")");
            }
            Expr::PrivateIn { name, right, .. } => { self.put("(#"); self.put(name); self.put(" in "); self.expr(right); self.put(")"); }
        }
    }
}

const fn binary(op: BinaryOp) -> &'static str {
    match op { BinaryOp::Add => "+", BinaryOp::Sub => "-", BinaryOp::Mul => "*", BinaryOp::Div => "/",
        BinaryOp::Mod => "%", BinaryOp::Pow => "**", BinaryOp::BitAnd => "&", BinaryOp::BitOr => "|",
        BinaryOp::BitXor => "^", BinaryOp::Shl => "<<", BinaryOp::Shr => ">>", BinaryOp::UShr => ">>>",
        BinaryOp::Seq => "===", BinaryOp::Sne => "!==", BinaryOp::Aeq => "==", BinaryOp::Ane => "!=",
        BinaryOp::Lt => "<", BinaryOp::Le => "<=", BinaryOp::Gt => ">", BinaryOp::Ge => ">=",
        BinaryOp::In => "in", BinaryOp::Instanceof => "instanceof" }
}
const fn logical(op: LogicalOp) -> &'static str {
    match op { LogicalOp::And => "&&", LogicalOp::Or => "||", LogicalOp::Nullish => "??" }
}
