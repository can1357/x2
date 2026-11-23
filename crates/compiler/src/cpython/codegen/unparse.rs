//! Annotations as source text under `from __future__ import annotations`: a port of
//! `Python/ast_unparse.c` (`_PyAST_ExprAsUnicode`), with the `repr` of the constants it
//! writes.

use frontend::ast::{
    Arg, Arguments, BoolOp, CmpOp, Comprehension, ConstId, Constant, ConstantKind, Conversion,
    Expr, ExprId, Keyword, List, Operator, PyStr, UnaryOp,
};

use super::Codegen;

/// Operator precedence levels (`PR_*`).
mod pr {
    /// `PR_TUPLE`.
    pub const TUPLE: u8 = 0;
    /// `PR_TEST`: `if`-`else`, `lambda`.
    pub const TEST: u8 = 1;
    /// `PR_OR`.
    pub const OR: u8 = 2;
    /// `PR_AND`.
    pub const AND: u8 = 3;
    /// `PR_NOT`.
    pub const NOT: u8 = 4;
    /// `PR_CMP`.
    pub const CMP: u8 = 5;
    /// `PR_EXPR` (= `PR_BOR`).
    pub const EXPR: u8 = 6;
    /// `PR_BXOR`.
    pub const BXOR: u8 = 7;
    /// `PR_BAND`.
    pub const BAND: u8 = 8;
    /// `PR_SHIFT`.
    pub const SHIFT: u8 = 9;
    /// `PR_ARITH`.
    pub const ARITH: u8 = 10;
    /// `PR_TERM`.
    pub const TERM: u8 = 11;
    /// `PR_FACTOR`.
    pub const FACTOR: u8 = 12;
    /// `PR_POWER`.
    pub const POWER: u8 = 13;
    /// `PR_AWAIT`.
    pub const AWAIT: u8 = 14;
    /// `PR_ATOM`.
    pub const ATOM: u8 = 15;
}

/// A text being built from code points (the `PyUnicodeWriter`).
struct Writer<'a> {
    /// The tree.
    ast: &'a frontend::ast::Ast,
    /// The text so far, as code points.
    out: Vec<u32>,
}

impl Codegen<'_> {
    /// `_PyAST_ExprAsUnicode`: the source text of annotation `e`.
    pub(super) fn expr_as_unicode(&self, e: ExprId) -> Vec<u32> {
        let mut writer = Writer {
            ast: self.ast,
            out: Vec::new(),
        };
        writer.expr(e, pr::TEST);
        writer.out
    }
}

/// Whether Python's `str.isprintable` holds for `cp`, approximated without the Unicode
/// database: control, format, surrogate, private-use and separator characters are not.
fn is_printable(cp: u32) -> bool {
    if cp == 0x20 {
        return true;
    }
    let Some(ch) = char::from_u32(cp) else {
        return false;
    };
    !(ch.is_control()
        || ch.is_whitespace()
        || matches!(cp,
            0xad | 0x600..=0x605 | 0x61c | 0x6dd | 0x70f | 0x200b..=0x200f | 0x202a..=0x202e
            | 0x2060..=0x206f | 0xfeff | 0xfff9..=0xfffb | 0xe000..=0xf8ff | 0xe0001
            | 0xe0020..=0xe007f | 0xf0000..)
        || cp & 0xfffe == 0xfffe)
}

/// Python's `float.__repr__` (`'r'` format, shortest round-trip digits); `add_dot_0` adds
/// `.0` to integral values written without an exponent, as `repr(float)` does and
/// `repr(complex)` does not.
pub(super) fn float_repr(value: f64, add_dot_0: bool) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    let sign = if value.is_sign_negative() { "-" } else { "" };
    if value.is_infinite() {
        return format!("{sign}inf");
    }
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("scientific notation has an exponent");
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let decpt = exponent.parse::<i32>().expect("a decimal exponent") + 1;
    let n = digits.len() as i32;
    let body = if decpt <= -4 || decpt > 16 {
        let exp = decpt - 1;
        let (first, rest) = digits.split_at(1);
        let dot = if rest.is_empty() { "" } else { "." };
        let exp_sign = if exp < 0 { '-' } else { '+' };
        format!("{first}{dot}{rest}e{exp_sign}{:02}", exp.abs())
    } else if decpt <= 0 {
        format!("0.{}{digits}", "0".repeat((-decpt) as usize))
    } else if decpt >= n {
        let zeros = "0".repeat((decpt - n) as usize);
        let tail = if add_dot_0 { ".0" } else { "" };
        format!("{digits}{zeros}{tail}")
    } else {
        let (whole, fraction) = digits.split_at(decpt as usize);
        format!("{whole}.{fraction}")
    };
    format!("{sign}{body}")
}

impl Writer<'_> {
    /// Appends ASCII text.
    fn s(&mut self, text: &str) {
        self.out.extend(text.chars().map(u32::from));
    }

    /// Appends ASCII text when `cond`.
    fn s_if(&mut self, cond: bool, text: &str) {
        if cond {
            self.s(text);
        }
    }

    /// Appends an identifier.
    fn name(&mut self, name: frontend::ast::Name) {
        let ast = self.ast;
        self.s(&ast[name]);
    }

    /// `repr` of a `str` (`unicode_repr`).
    fn str_repr(&mut self, text: &[u32]) {
        let (single, double) = (u32::from('\''), u32::from('"'));
        let quote = if text.contains(&single) && !text.contains(&double) {
            double
        } else {
            single
        };
        self.out.push(quote);
        for &cp in text {
            match cp {
                _ if cp == quote || cp == u32::from('\\') => {
                    self.out.push(u32::from('\\'));
                    self.out.push(cp);
                }
                0x09 => self.s("\\t"),
                0x0a => self.s("\\n"),
                0x0d => self.s("\\r"),
                0..0x20 | 0x7f => self.s(&format!("\\x{cp:02x}")),
                0x20..0x7f => self.out.push(cp),
                _ if is_printable(cp) => self.out.push(cp),
                0x80..=0xff => self.s(&format!("\\x{cp:02x}")),
                0x100..=0xffff => self.s(&format!("\\u{cp:04x}")),
                _ => self.s(&format!("\\U{cp:08x}")),
            }
        }
        self.out.push(quote);
    }

    /// `append_repr` of a pooled constant (`inf` written `1e309`).
    fn constant_repr(&mut self, id: ConstId) {
        let ast = self.ast;
        match ast.constant(id) {
            Constant::None => self.s("None"),
            Constant::Bool(value) => self.s(if value { "True" } else { "False" }),
            Constant::Ellipsis => self.s("Ellipsis"),
            Constant::Int(value) => self.s(&value.to_string()),
            Constant::Float(value) => {
                self.s(&float_repr(value, true).replace("inf", "1e309"));
            }
            Constant::Complex(imag) => {
                let text = format!("{}j", float_repr(imag, false));
                self.s(&text.replace("inf", "1e309"));
            }
            Constant::Str(text) => {
                let text: Vec<u32> = text.code_points().collect();
                self.str_repr(&text);
            }
            Constant::Bytes(bytes) => {
                let quote = if bytes.contains(&b'\'') && !bytes.contains(&b'"') {
                    b'"'
                } else {
                    b'\''
                };
                self.s("b");
                self.out.push(u32::from(quote));
                for &byte in bytes {
                    match byte {
                        _ if byte == quote || byte == b'\\' => {
                            self.out.push(u32::from(b'\\'));
                            self.out.push(u32::from(byte));
                        }
                        b'\t' => self.s("\\t"),
                        b'\n' => self.s("\\n"),
                        b'\r' => self.s("\\r"),
                        0x20..0x7f => self.out.push(u32::from(byte)),
                        _ => self.s(&format!("\\x{byte:02x}")),
                    }
                }
                self.out.push(u32::from(quote));
            }
        }
    }

    /// `append_ast_expr`.
    fn expr(&mut self, e: ExprId, level: u8) {
        let ast = self.ast;
        match ast[e] {
            Expr::BoolOp { op, values } => {
                let (text, p) = if op == BoolOp::And {
                    (" and ", pr::AND)
                } else {
                    (" or ", pr::OR)
                };
                self.s_if(level > p, "(");
                for (i, &value) in ast[values].iter().enumerate() {
                    self.s_if(i > 0, text);
                    self.expr(value, p + 1);
                }
                self.s_if(level > p, ")");
            }
            Expr::BinOp { left, op, right } => {
                let (text, p) = match op {
                    Operator::Add => (" + ", pr::ARITH),
                    Operator::Sub => (" - ", pr::ARITH),
                    Operator::Mult => (" * ", pr::TERM),
                    Operator::MatMult => (" @ ", pr::TERM),
                    Operator::Div => (" / ", pr::TERM),
                    Operator::Mod => (" % ", pr::TERM),
                    Operator::LShift => (" << ", pr::SHIFT),
                    Operator::RShift => (" >> ", pr::SHIFT),
                    Operator::BitOr => (" | ", pr::EXPR),
                    Operator::BitXor => (" ^ ", pr::BXOR),
                    Operator::BitAnd => (" & ", pr::BAND),
                    Operator::FloorDiv => (" // ", pr::TERM),
                    Operator::Pow => (" ** ", pr::POWER),
                };
                let rassoc = u8::from(op == Operator::Pow);
                self.s_if(level > p, "(");
                self.expr(left, p + rassoc);
                self.s(text);
                self.expr(right, p + 1 - rassoc);
                self.s_if(level > p, ")");
            }
            Expr::UnaryOp { op, operand } => {
                let (text, p) = match op {
                    UnaryOp::Invert => ("~", pr::FACTOR),
                    UnaryOp::Not => ("not ", pr::NOT),
                    UnaryOp::UAdd => ("+", pr::FACTOR),
                    UnaryOp::USub => ("-", pr::FACTOR),
                };
                self.s_if(level > p, "(");
                self.s(text);
                self.expr(operand, p);
                self.s_if(level > p, ")");
            }
            Expr::Lambda { args, body } => {
                self.s_if(level > pr::TEST, "(");
                let args = ast[args];
                let positional = args.args.len() + args.posonlyargs.len();
                self.s(if positional > 0 { "lambda " } else { "lambda" });
                self.args(&args);
                self.s(": ");
                self.expr(body, pr::TEST);
                self.s_if(level > pr::TEST, ")");
            }
            Expr::IfExp { test, body, orelse } => {
                self.s_if(level > pr::TEST, "(");
                self.expr(body, pr::TEST + 1);
                self.s(" if ");
                self.expr(test, pr::TEST + 1);
                self.s(" else ");
                self.expr(orelse, pr::TEST);
                self.s_if(level > pr::TEST, ")");
            }
            Expr::Dict { keys, values } => {
                self.s("{");
                for (i, (&key, &value)) in ast[keys].iter().zip(&ast[values]).enumerate() {
                    self.s_if(i > 0, ", ");
                    if let Some(key) = key {
                        self.expr(key, pr::TEST);
                        self.s(": ");
                        self.expr(value, pr::TEST);
                    } else {
                        self.s("**");
                        self.expr(value, pr::EXPR);
                    }
                }
                self.s("}");
            }
            Expr::Set { elts } => self.sequence("{", elts, "}"),
            Expr::List { elts, .. } => self.sequence("[", elts, "]"),
            Expr::GeneratorExp { elt, generators } => {
                self.s("(");
                self.expr(elt, pr::TEST);
                self.comprehensions(generators);
                self.s(")");
            }
            Expr::ListComp { elt, generators } => {
                self.s("[");
                self.expr(elt, pr::TEST);
                self.comprehensions(generators);
                self.s("]");
            }
            Expr::SetComp { elt, generators } => {
                self.s("{");
                self.expr(elt, pr::TEST);
                self.comprehensions(generators);
                self.s("}");
            }
            Expr::DictComp {
                key,
                value,
                generators,
            } => {
                self.s("{");
                if let Some(value) = value {
                    self.expr(key, pr::TEST);
                    self.s(": ");
                    self.expr(value, pr::TEST);
                } else {
                    self.s("**");
                    self.expr(key, pr::TEST);
                }
                self.comprehensions(generators);
                self.s("}");
            }
            Expr::Yield { value } => match value {
                None => self.s("(yield)"),
                Some(value) => {
                    self.s("(yield ");
                    self.expr(value, pr::TEST);
                    self.s(")");
                }
            },
            Expr::YieldFrom { value } => {
                self.s("(yield from ");
                self.expr(value, pr::TEST);
                self.s(")");
            }
            Expr::Await { value } => {
                self.s_if(level > pr::AWAIT, "(");
                self.s("await ");
                self.expr(value, pr::ATOM);
                self.s_if(level > pr::AWAIT, ")");
            }
            Expr::Compare {
                left,
                ops,
                comparators,
            } => {
                self.s_if(level > pr::CMP, "(");
                self.expr(left, pr::CMP + 1);
                for (&op, &comparator) in ast[ops].iter().zip(&ast[comparators]) {
                    self.s(match op {
                        CmpOp::Eq => " == ",
                        CmpOp::NotEq => " != ",
                        CmpOp::Lt => " < ",
                        CmpOp::LtE => " <= ",
                        CmpOp::Gt => " > ",
                        CmpOp::GtE => " >= ",
                        CmpOp::Is => " is ",
                        CmpOp::IsNot => " is not ",
                        CmpOp::In => " in ",
                        CmpOp::NotIn => " not in ",
                    });
                    self.expr(comparator, pr::CMP + 1);
                }
                self.s_if(level > pr::CMP, ")");
            }
            Expr::Call {
                func,
                args,
                keywords,
            } => self.call(func, args, keywords),
            Expr::Constant { value, kind } => {
                if matches!(ast.constant(value), Constant::Ellipsis) {
                    self.s("...");
                    return;
                }
                if kind == ConstantKind::U {
                    self.s("u");
                }
                self.constant_repr(value);
            }
            Expr::JoinedStr { values } => self.joined_str(values, false),
            Expr::TemplateStr { values } => {
                let body = self.ftstring_body(values, false);
                self.s("t");
                self.str_repr(&body);
            }
            Expr::FormattedValue {
                value,
                conversion,
                format_spec,
            } => {
                let mut inner = Writer {
                    ast,
                    out: Vec::new(),
                };
                inner.expr(value, pr::TEST + 1);
                self.interpolation_str(&inner.out);
                self.conversion(conversion);
                self.format_spec(format_spec);
                self.s("}");
            }
            Expr::Interpolation {
                str,
                conversion,
                format_spec,
                ..
            } => {
                let text: Vec<u32> = match ast.constant(str) {
                    Constant::Str(text) => text.code_points().collect(),
                    _ => Vec::new(),
                };
                self.interpolation_str(&text);
                self.conversion(conversion);
                self.format_spec(format_spec);
                self.s("}");
            }
            Expr::Attribute { value, attr, .. } => {
                self.expr(value, pr::ATOM);
                let int = matches!(ast[value], Expr::Constant { value, .. }
                    if matches!(ast.constant(value), Constant::Int(_)));
                self.s(if int { " ." } else { "." });
                self.name(attr);
            }
            Expr::Subscript { value, slice, .. } => {
                self.expr(value, pr::ATOM);
                self.s("[");
                self.expr(slice, pr::TUPLE);
                self.s("]");
            }
            Expr::Starred { value, .. } => {
                self.s("*");
                self.expr(value, pr::EXPR);
            }
            Expr::Slice { lower, upper, step } => {
                if let Some(lower) = lower {
                    self.expr(lower, pr::TEST);
                }
                self.s(":");
                if let Some(upper) = upper {
                    self.expr(upper, pr::TEST);
                }
                if let Some(step) = step {
                    self.s(":");
                    self.expr(step, pr::TEST);
                }
            }
            Expr::Name { id, .. } => self.name(id),
            Expr::Tuple { elts, .. } => {
                let elts = &ast[elts];
                if elts.is_empty() {
                    self.s("()");
                    return;
                }
                self.s_if(level > pr::TUPLE, "(");
                for (i, &elt) in elts.iter().enumerate() {
                    self.s_if(i > 0, ", ");
                    self.expr(elt, pr::TEST);
                }
                self.s_if(elts.len() == 1, ",");
                self.s_if(level > pr::TUPLE, ")");
            }
            Expr::NamedExpr { target, value } => {
                self.s_if(level > pr::TUPLE, "(");
                self.expr(target, pr::ATOM);
                self.s(" := ");
                self.expr(value, pr::ATOM);
                self.s_if(level > pr::TUPLE, ")");
            }
        }
    }

    /// `append_ast_set` / `append_ast_list`.
    fn sequence(&mut self, open: &str, elts: List<ExprId>, close: &str) {
        let ast = self.ast;
        self.s(open);
        for (i, &elt) in ast[elts].iter().enumerate() {
            self.s_if(i > 0, ", ");
            self.expr(elt, pr::TEST);
        }
        self.s(close);
    }

    /// `append_ast_comprehensions`.
    fn comprehensions(&mut self, generators: List<Comprehension>) {
        let ast = self.ast;
        for generator in &ast[generators] {
            self.s(if generator.is_async {
                " async for "
            } else {
                " for "
            });
            self.expr(generator.target, pr::TUPLE);
            self.s(" in ");
            self.expr(generator.iter, pr::TEST + 1);
            for &test in &ast[generator.ifs] {
                self.s(" if ");
                self.expr(test, pr::TEST + 1);
            }
        }
    }

    /// `append_ast_arg`.
    fn arg(&mut self, arg: &Arg) {
        self.name(arg.arg);
        if let Some(annotation) = arg.annotation {
            self.s(": ");
            self.expr(annotation, pr::TEST);
        }
    }

    /// `append_ast_args`.
    fn args(&mut self, args: &Arguments) {
        let ast = self.ast;
        let mut first = true;
        let mut separator = |writer: &mut Self| {
            writer.s_if(!first, ", ");
            first = false;
        };
        let (posonly, positional, defaults) =
            (&ast[args.posonlyargs], &ast[args.args], &ast[args.defaults]);
        let total = posonly.len() + positional.len();
        for (i, arg) in posonly.iter().chain(positional).enumerate() {
            separator(self);
            self.arg(arg);
            if let Some(di) = (i + defaults.len()).checked_sub(total) {
                self.s("=");
                self.expr(defaults[di], pr::TEST);
            }
            if !posonly.is_empty() && i + 1 == posonly.len() {
                self.s(", /");
            }
        }
        let kwonly = &ast[args.kwonlyargs];
        if args.vararg.is_some() || !kwonly.is_empty() {
            separator(self);
            self.s("*");
            if let Some(vararg) = &args.vararg {
                self.arg(vararg);
            }
        }
        let kw_defaults = &ast[args.kw_defaults];
        for (i, arg) in kwonly.iter().enumerate() {
            separator(self);
            self.arg(arg);
            if let Some(di) = (i + kw_defaults.len()).checked_sub(kwonly.len())
                && let Some(default) = kw_defaults[di]
            {
                self.s("=");
                self.expr(default, pr::TEST);
            }
        }
        if let Some(kwarg) = &args.kwarg {
            separator(self);
            self.s("**");
            self.arg(kwarg);
        }
    }

    /// `append_ast_call`.
    fn call(&mut self, func: ExprId, args: List<ExprId>, keywords: List<Keyword>) {
        let ast = self.ast;
        self.expr(func, pr::ATOM);
        let (args, keywords) = (&ast[args], &ast[keywords]);
        if let [arg] = *args
            && keywords.is_empty()
            && matches!(ast[arg], Expr::GeneratorExp { .. })
        {
            self.expr(arg, pr::TEST);
            return;
        }
        self.s("(");
        let mut first = true;
        for &arg in args {
            self.s_if(!first, ", ");
            first = false;
            self.expr(arg, pr::TEST);
        }
        for keyword in keywords {
            self.s_if(!first, ", ");
            first = false;
            match keyword.arg {
                None => self.s("**"),
                Some(name) => {
                    self.name(name);
                    self.s("=");
                }
            }
            self.expr(keyword.value, pr::TEST);
        }
        self.s(")");
    }

    /// `append_joinedstr`.
    fn joined_str(&mut self, values: List<ExprId>, is_format_spec: bool) {
        let body = self.ftstring_body(values, is_format_spec);
        if is_format_spec {
            self.out.extend(body);
        } else {
            self.s("f");
            self.str_repr(&body);
        }
    }

    /// `build_ftstring_body`.
    fn ftstring_body(&self, values: List<ExprId>, is_format_spec: bool) -> Vec<u32> {
        let ast = self.ast;
        let mut body = Writer {
            ast,
            out: Vec::new(),
        };
        for &value in &ast[values] {
            body.fstring_element(value, is_format_spec);
        }
        body.out
    }

    /// `append_fstring_element`.
    fn fstring_element(&mut self, e: ExprId, is_format_spec: bool) {
        let ast = self.ast;
        match ast[e] {
            Expr::Constant { value, .. } => {
                if let Constant::Str(text) = ast.constant(value) {
                    self.escaped_braces(text);
                }
            }
            Expr::JoinedStr { values } => self.joined_str(values, is_format_spec),
            _ => self.expr(e, pr::TEST),
        }
    }

    /// `append_fstring_unicode`: literal text with braces doubled.
    fn escaped_braces(&mut self, text: PyStr<'_>) {
        for cp in text.code_points() {
            self.out.push(cp);
            if cp == u32::from('{') || cp == u32::from('}') {
                self.out.push(cp);
            }
        }
    }

    /// `append_interpolation_str`.
    fn interpolation_str(&mut self, text: &[u32]) {
        self.s(if text.first() == Some(&u32::from('{')) {
            "{ "
        } else {
            "{"
        });
        self.out.extend_from_slice(text);
    }

    /// `append_interpolation_conversion`.
    fn conversion(&mut self, conversion: Conversion) {
        match conversion {
            Conversion::None => {}
            Conversion::Ascii => self.s("!a"),
            Conversion::Repr => self.s("!r"),
            Conversion::Str => self.s("!s"),
        }
    }

    /// `append_interpolation_format_spec`.
    fn format_spec(&mut self, spec: Option<ExprId>) {
        if let Some(spec) = spec {
            self.s(":");
            self.fstring_element(spec, true);
        }
    }
}
