//! Annotations as source text under `from __future__ import annotations`.
//!
//! A port of CPython 3.15's `_PyAST_ExprAsUnicode` (`Python/ast_unparse.c`), which is not
//! `ast.unparse`: it knows only expressions, parenthesises by its own precedence table and
//! has its own quirks (`lambda*a: 0`, `1 .real`, `1e309` for infinity), all reproduced here.
//! Constants print as their Python `repr`.

use std::fmt::Write;
use std::iter;

use frontend::ast::{
    Arg, Arguments, Ast, BoolOp, CmpOp, Comprehension, Constant, ConstantKind, Conversion, Expr,
    ExprId, Keyword, List, Operator, PyStr, PyString, UnaryOp,
};
use unicode::isprintable;

// Precedence levels of `ast_unparse.c`, lowest first.
const TUPLE: u8 = 0;
const TEST: u8 = 1;
const OR: u8 = 2;
const AND: u8 = 3;
const NOT: u8 = 4;
const CMP: u8 = 5;
const EXPR: u8 = 6;
const BOR: u8 = EXPR;
const BXOR: u8 = 7;
const BAND: u8 = 8;
const SHIFT: u8 = 9;
const ARITH: u8 = 10;
const TERM: u8 = 11;
const FACTOR: u8 = 12;
const POWER: u8 = 13;
const AWAIT: u8 = 14;
const ATOM: u8 = 15;

/// The text CPython stores for annotation `id` under `from __future__ import annotations`.
pub fn annotation_text(ast: &Ast, id: ExprId) -> String {
    let mut out = String::new();
    Unparser { ast }.expr(id, TEST, &mut out);
    out
}

/// Python's `repr` of a float: the shortest round-tripping digits, exponent notation outside
/// `1e-4 <= |x| < 1e16`; `add_dot_zero` appends `.0` to integral values (floats do, the
/// parts of a complex do not).
fn float_repr(value: f64, add_dot_zero: bool, out: &mut String) {
    if value.is_nan() {
        out.push_str("nan");
        return;
    }
    if value.is_infinite() {
        out.push_str(if value > 0.0 { "inf" } else { "-inf" });
        return;
    }
    let scientific = format!("{value:e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("scientific formatting prints an exponent");
    let exponent: i32 = exponent
        .parse()
        .expect("scientific formatting prints a decimal exponent");
    if mantissa.starts_with('-') {
        out.push('-');
    }
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let point = exponent + 1;
    if point <= -4 || point > 16 {
        let (first, rest) = digits.split_at(1);
        out.push_str(first);
        if !rest.is_empty() {
            out.push('.');
            out.push_str(rest);
        }
        let sign = if exponent < 0 { '-' } else { '+' };
        let _ = write!(out, "e{sign}{:02}", exponent.unsigned_abs());
    } else if point <= 0 {
        out.push_str("0.");
        out.extend(iter::repeat_n('0', point.unsigned_abs() as usize));
        out.push_str(&digits);
    } else {
        let point = point.unsigned_abs() as usize;
        if point >= digits.len() {
            out.push_str(&digits);
            out.extend(iter::repeat_n('0', point - digits.len()));
            if add_dot_zero {
                out.push_str(".0");
            }
        } else {
            let (whole, fraction) = digits.split_at(point);
            out.push_str(whole);
            out.push('.');
            out.push_str(fraction);
        }
    }
}

/// The quote `repr` chooses: `"` only when the text has `'` and no `"`.
fn quote_for(mut units: impl Iterator<Item = u32> + Clone) -> u32 {
    let single = units.clone().any(|unit| unit == u32::from(b'\''));
    let double = units.any(|unit| unit == u32::from(b'"'));
    if single && !double {
        u32::from(b'"')
    } else {
        u32::from(b'\'')
    }
}

/// Appends the escape `repr` uses for a code unit it does not print literally, if any.
fn escape(unit: u32, quote: u32, out: &mut String) -> bool {
    match unit {
        _ if unit == quote || unit == u32::from(b'\\') => {
            out.push('\\');
            out.push(char::from_u32(unit).expect("an ASCII quote or backslash"));
        }
        0x09 => out.push_str("\\t"),
        0x0a => out.push_str("\\n"),
        0x0d => out.push_str("\\r"),
        0..0x20 | 0x7f => {
            let _ = write!(out, "\\x{unit:02x}");
        }
        _ => return false,
    }
    true
}

/// Python's `repr` of a `str`.
fn str_repr(text: PyStr<'_>, out: &mut String) {
    let quote = quote_for(text.code_points());
    let quote_char = char::from_u32(quote).expect("an ASCII quote");
    out.push(quote_char);
    for cp in text.code_points() {
        if escape(cp, quote, out) {
            continue;
        }
        match char::from_u32(cp) {
            Some(c) if cp < 0x7f || isprintable(cp) => out.push(c),
            _ if cp <= 0xff => {
                let _ = write!(out, "\\x{cp:02x}");
            }
            _ if cp <= 0xffff => {
                let _ = write!(out, "\\u{cp:04x}");
            }
            _ => {
                let _ = write!(out, "\\U{cp:08x}");
            }
        }
    }
    out.push(quote_char);
}

/// Python's `repr` of a `bytes`.
fn bytes_repr(bytes: &[u8], out: &mut String) {
    let quote = quote_for(bytes.iter().map(|&byte| u32::from(byte)));
    let quote_char = char::from_u32(quote).expect("an ASCII quote");
    out.push('b');
    out.push(quote_char);
    for &byte in bytes {
        if escape(u32::from(byte), quote, out) {
            continue;
        }
        if byte < 0x7f {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "\\x{byte:02x}");
        }
    }
    out.push(quote_char);
}

/// Python's `repr` of a literal constant, with infinities spelled `1e309` so the text
/// evaluates back to them.
fn constant_repr(constant: Constant<'_>, out: &mut String) {
    match constant {
        Constant::None => out.push_str("None"),
        Constant::Bool(true) => out.push_str("True"),
        Constant::Bool(false) => out.push_str("False"),
        Constant::Ellipsis => out.push_str("Ellipsis"),
        Constant::Int(value) => {
            let _ = write!(out, "{value}");
        }
        Constant::Float(value) if value.is_infinite() => out.push_str("1e309"),
        Constant::Float(value) => float_repr(value, true, out),
        Constant::Complex(imag) => {
            if imag.is_infinite() {
                out.push_str("1e309");
            } else {
                float_repr(imag, false, out);
            }
            out.push('j');
        }
        Constant::Str(text) => str_repr(text, out),
        Constant::Bytes(bytes) => bytes_repr(bytes, out),
    }
}

/// The unparser of `ast_unparse.c` over one tree.
#[derive(Clone, Copy)]
struct Unparser<'a> {
    ast: &'a Ast,
}

impl Unparser<'_> {
    /// `append_ast_expr`: expression `id` in a context of precedence `level`.
    fn expr(self, id: ExprId, level: u8, out: &mut String) {
        let ast = self.ast;
        match ast[id] {
            Expr::BoolOp { op, values } => {
                let (text, precedence) = match op {
                    BoolOp::And => (" and ", AND),
                    BoolOp::Or => (" or ", OR),
                };
                Self::parenthesised(level > precedence, out, |out| {
                    for (index, &value) in ast[values].iter().enumerate() {
                        if index > 0 {
                            out.push_str(text);
                        }
                        self.expr(value, precedence + 1, out);
                    }
                });
            }
            Expr::BinOp { left, op, right } => {
                let (text, precedence) = binary(op);
                let right_associative = u8::from(matches!(op, Operator::Pow));
                Self::parenthesised(level > precedence, out, |out| {
                    self.expr(left, precedence + right_associative, out);
                    out.push_str(text);
                    self.expr(right, precedence + 1 - right_associative, out);
                });
            }
            Expr::UnaryOp { op, operand } => {
                let (text, precedence) = match op {
                    UnaryOp::Invert => ("~", FACTOR),
                    UnaryOp::Not => ("not ", NOT),
                    UnaryOp::UAdd => ("+", FACTOR),
                    UnaryOp::USub => ("-", FACTOR),
                };
                Self::parenthesised(level > precedence, out, |out| {
                    out.push_str(text);
                    self.expr(operand, precedence, out);
                });
            }
            Expr::Lambda { args, body } => {
                let args = ast[args];
                Self::parenthesised(level > TEST, out, |out| {
                    let positional = args.posonlyargs.len() + args.args.len();
                    out.push_str(if positional > 0 { "lambda " } else { "lambda" });
                    self.arguments(args, out);
                    out.push_str(": ");
                    self.expr(body, TEST, out);
                });
            }
            Expr::IfExp { test, body, orelse } => {
                Self::parenthesised(level > TEST, out, |out| {
                    self.expr(body, TEST + 1, out);
                    out.push_str(" if ");
                    self.expr(test, TEST + 1, out);
                    out.push_str(" else ");
                    self.expr(orelse, TEST, out);
                });
            }
            Expr::Dict { keys, values } => {
                out.push('{');
                for (index, (&key, &value)) in ast[keys].iter().zip(&ast[values]).enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    if let Some(key) = key {
                        self.expr(key, TEST, out);
                        out.push_str(": ");
                        self.expr(value, TEST, out);
                    } else {
                        out.push_str("**");
                        self.expr(value, EXPR, out);
                    }
                }
                out.push('}');
            }
            Expr::Set { elts } => self.sequence('{', elts, '}', out),
            Expr::List { elts, .. } => self.sequence('[', elts, ']', out),
            Expr::Tuple { elts, .. } => {
                if elts.is_empty() {
                    out.push_str("()");
                    return;
                }
                Self::parenthesised(level > TUPLE, out, |out| {
                    self.items(elts, out);
                    if elts.len() == 1 {
                        out.push(',');
                    }
                });
            }
            Expr::GeneratorExp { elt, generators } => {
                self.comprehension('(', "", elt, None, generators, ')', out);
            }
            Expr::ListComp { elt, generators } => {
                self.comprehension('[', "", elt, None, generators, ']', out);
            }
            Expr::SetComp { elt, generators } => {
                self.comprehension('{', "", elt, None, generators, '}', out);
            }
            Expr::DictComp {
                key,
                value,
                generators,
            } => {
                // PEP 798: `{**key for ...}` when there is no value.
                let prefix = if value.is_some() { "" } else { "**" };
                self.comprehension('{', prefix, key, value, generators, '}', out);
            }
            Expr::Yield { value: None } => out.push_str("(yield)"),
            Expr::Yield { value: Some(value) } => {
                out.push_str("(yield ");
                self.expr(value, TEST, out);
                out.push(')');
            }
            Expr::YieldFrom { value } => {
                out.push_str("(yield from ");
                self.expr(value, TEST, out);
                out.push(')');
            }
            Expr::Await { value } => {
                Self::parenthesised(level > AWAIT, out, |out| {
                    out.push_str("await ");
                    self.expr(value, ATOM, out);
                });
            }
            Expr::Compare {
                left,
                ops,
                comparators,
            } => {
                Self::parenthesised(level > CMP, out, |out| {
                    self.expr(left, CMP + 1, out);
                    for (&op, &comparator) in ast[ops].iter().zip(&ast[comparators]) {
                        out.push_str(comparison(op));
                        self.expr(comparator, CMP + 1, out);
                    }
                });
            }
            Expr::Call {
                func,
                args,
                keywords,
            } => self.call(func, args, keywords, out),
            Expr::Constant { value, kind } => {
                let constant = ast.constant(value);
                if constant == Constant::Ellipsis {
                    out.push_str("...");
                    return;
                }
                if kind == ConstantKind::U {
                    out.push('u');
                }
                constant_repr(constant, out);
            }
            Expr::JoinedStr { .. }
            | Expr::TemplateStr { .. }
            | Expr::FormattedValue { .. }
            | Expr::Interpolation { .. } => {
                let mut text = PyString::new();
                self.element(id, false, &mut text);
                // A quoted f-string or t-string has its surrogates escaped, so this is exact;
                // the parser never produces a bare replacement field outside one.
                out.push_str(&String::from_utf8_lossy(text.as_py_str().as_bytes()));
            }
            Expr::Attribute { value, attr, .. } => {
                self.expr(value, ATOM, out);
                // An int literal needs a space before the dot to stay unambiguous.
                let int_literal = match ast[value] {
                    Expr::Constant { value: literal, .. } => {
                        matches!(ast.constant(literal), Constant::Int(_))
                    }
                    _ => false,
                };
                out.push_str(if int_literal { " ." } else { "." });
                out.push_str(&ast[attr]);
            }
            Expr::Subscript { value, slice, .. } => {
                self.expr(value, ATOM, out);
                out.push('[');
                self.expr(slice, TUPLE, out);
                out.push(']');
            }
            Expr::Starred { value, .. } => {
                out.push('*');
                self.expr(value, EXPR, out);
            }
            Expr::Slice { lower, upper, step } => {
                if let Some(lower) = lower {
                    self.expr(lower, TEST, out);
                }
                out.push(':');
                if let Some(upper) = upper {
                    self.expr(upper, TEST, out);
                }
                if let Some(step) = step {
                    out.push(':');
                    self.expr(step, TEST, out);
                }
            }
            Expr::Name { id, .. } => out.push_str(&ast[id]),
            Expr::NamedExpr { target, value } => {
                Self::parenthesised(level > TUPLE, out, |out| {
                    self.expr(target, ATOM, out);
                    out.push_str(" := ");
                    self.expr(value, ATOM, out);
                });
            }
        }
    }

    /// Runs `body`, wrapped in parentheses when `wrap`.
    fn parenthesised(wrap: bool, out: &mut String, body: impl FnOnce(&mut String)) {
        if wrap {
            out.push('(');
        }
        body(out);
        if wrap {
            out.push(')');
        }
    }

    /// Items at `TEST` level, separated by `, `.
    fn items(self, items: List<ExprId>, out: &mut String) {
        for (index, &item) in self.ast[items].iter().enumerate() {
            if index > 0 {
                out.push_str(", ");
            }
            self.expr(item, TEST, out);
        }
    }

    /// A list or set display.
    fn sequence(self, open: char, items: List<ExprId>, close: char, out: &mut String) {
        out.push(open);
        self.items(items, out);
        out.push(close);
    }

    /// A comprehension: the element (`key: value` for a dict) and its clauses.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors CPython's comprehension unparser parts"
    )]
    fn comprehension(
        self,
        open: char,
        prefix: &str,
        element: ExprId,
        value: Option<ExprId>,
        generators: List<Comprehension>,
        close: char,
        out: &mut String,
    ) {
        out.push(open);
        out.push_str(prefix);
        self.expr(element, TEST, out);
        if let Some(value) = value {
            out.push_str(": ");
            self.expr(value, TEST, out);
        }
        for clause in &self.ast[generators] {
            out.push_str(if clause.is_async {
                " async for "
            } else {
                " for "
            });
            self.expr(clause.target, TUPLE, out);
            out.push_str(" in ");
            self.expr(clause.iter, TEST + 1, out);
            for &condition in &self.ast[clause.ifs] {
                out.push_str(" if ");
                self.expr(condition, TEST + 1, out);
            }
        }
        out.push(close);
    }

    /// `append_ast_call`; a lone generator-expression argument shares the call's parentheses.
    fn call(self, func: ExprId, args: List<ExprId>, keywords: List<Keyword>, out: &mut String) {
        let ast = self.ast;
        self.expr(func, ATOM, out);
        if let ([only], []) = (&ast[args], &ast[keywords])
            && let Expr::GeneratorExp { elt, generators } = ast[*only]
        {
            self.comprehension('(', "", elt, None, generators, ')', out);
            return;
        }
        out.push('(');
        let mut first = true;
        for &arg in &ast[args] {
            separate(&mut first, out);
            self.expr(arg, TEST, out);
        }
        for keyword in &ast[keywords] {
            separate(&mut first, out);
            match keyword.arg {
                Some(name) => {
                    out.push_str(&ast[name]);
                    out.push('=');
                }
                None => out.push_str("**"),
            }
            self.expr(keyword.value, TEST, out);
        }
        out.push(')');
    }

    /// `append_ast_args`: a lambda's parameters.
    fn arguments(self, args: Arguments, out: &mut String) {
        let ast = self.ast;
        let mut first = true;
        let posonly = args.posonlyargs.len();
        let positional = ast[args.posonlyargs].iter().chain(&ast[args.args]);
        let defaults = &ast[args.defaults];
        let undefaulted = posonly + args.args.len() - defaults.len();
        for (index, arg) in positional.enumerate() {
            separate(&mut first, out);
            self.arg(*arg, out);
            if let Some(default) = index.checked_sub(undefaulted) {
                out.push('=');
                self.expr(defaults[default], TEST, out);
            }
            if posonly > 0 && index + 1 == posonly {
                out.push_str(", /");
            }
        }
        if args.vararg.is_some() || !args.kwonlyargs.is_empty() {
            separate(&mut first, out);
            out.push('*');
            if let Some(vararg) = args.vararg {
                self.arg(vararg, out);
            }
        }
        for (arg, default) in ast[args.kwonlyargs].iter().zip(&ast[args.kw_defaults]) {
            separate(&mut first, out);
            self.arg(*arg, out);
            if let Some(default) = *default {
                out.push('=');
                self.expr(default, TEST, out);
            }
        }
        if let Some(kwarg) = args.kwarg {
            separate(&mut first, out);
            out.push_str("**");
            self.arg(kwarg, out);
        }
    }

    /// One parameter with its annotation.
    fn arg(self, arg: Arg, out: &mut String) {
        out.push_str(&self.ast[arg.arg]);
        if let Some(annotation) = arg.annotation {
            out.push_str(": ");
            self.expr(annotation, TEST, out);
        }
    }

    /// `append_joinedstr`: an f-string; inside a format spec only its body, unquoted.
    fn joined_str(self, values: List<ExprId>, format_spec: bool, out: &mut PyString) {
        let body = self.body(values, format_spec);
        if format_spec {
            out.push_py_str(body.as_py_str());
        } else {
            let mut quoted = String::from("f");
            str_repr(body.as_py_str(), &mut quoted);
            out.push_str(&quoted);
        }
    }

    /// `append_templatestr`: a t-string.
    fn template_str(self, values: List<ExprId>, out: &mut PyString) {
        let body = self.body(values, false);
        let mut quoted = String::from("t");
        str_repr(body.as_py_str(), &mut quoted);
        out.push_str(&quoted);
    }

    /// `build_ftstring_body`: the pieces of an f-string or t-string, before quoting.
    ///
    /// Pieces are code points, not UTF-8: a literal piece may hold a lone surrogate, which
    /// the enclosing `repr` escapes.
    fn body(self, values: List<ExprId>, format_spec: bool) -> PyString {
        let mut body = PyString::new();
        for &value in &self.ast[values] {
            self.element(value, format_spec, &mut body);
        }
        body
    }

    /// `append_fstring_element`: one piece of an f-string or t-string body.
    fn element(self, id: ExprId, format_spec: bool, out: &mut PyString) {
        let ast = self.ast;
        match ast[id] {
            Expr::Constant { value, .. } => {
                let Constant::Str(piece) = ast.constant(value) else {
                    panic!("an f-string piece is a str constant");
                };
                for cp in piece.code_points() {
                    match char::from_u32(cp) {
                        Some(brace @ ('{' | '}')) => {
                            out.push(brace);
                            out.push(brace);
                        }
                        _ => out.push_code_point(cp),
                    }
                }
            }
            Expr::JoinedStr { values } => self.joined_str(values, format_spec, out),
            Expr::TemplateStr { values } => self.template_str(values, out),
            Expr::FormattedValue {
                value,
                conversion,
                format_spec,
            } => {
                let mut text = String::new();
                // Above `TEST` so that a lambda's `:` is parenthesised.
                self.expr(value, TEST + 1, &mut text);
                open_field(text.starts_with('{'), out);
                out.push_str(&text);
                self.field_tail(conversion, format_spec, out);
            }
            Expr::Interpolation {
                str: source,
                conversion,
                format_spec,
                ..
            } => {
                let Constant::Str(text) = ast.constant(source) else {
                    panic!("an interpolation's text is a str constant");
                };
                open_field(text.code_points().next() == Some(u32::from(b'{')), out);
                out.push_py_str(text);
                self.field_tail(conversion, format_spec, out);
            }
            other => panic!("{other:?} is not an f-string or t-string piece"),
        }
    }

    /// The conversion, format spec and closing brace of a replacement field.
    fn field_tail(self, conversion: Conversion, format_spec: Option<ExprId>, out: &mut PyString) {
        match conversion {
            Conversion::None => {}
            Conversion::Str => out.push_str("!s"),
            Conversion::Repr => out.push_str("!r"),
            Conversion::Ascii => out.push_str("!a"),
        }
        if let Some(spec) = format_spec {
            out.push(':');
            self.element(spec, true, out);
        }
        out.push('}');
    }
}

/// The opening of a replacement field: `{ ` when the expression itself starts with `{`.
fn open_field(starts_with_brace: bool, out: &mut PyString) {
    out.push_str(if starts_with_brace { "{ " } else { "{" });
}

/// Writes `, ` before every item but the first.
fn separate(first: &mut bool, out: &mut String) {
    if !*first {
        out.push_str(", ");
    }
    *first = false;
}

/// A binary operator's text and precedence.
const fn binary(op: Operator) -> (&'static str, u8) {
    match op {
        Operator::Add => (" + ", ARITH),
        Operator::Sub => (" - ", ARITH),
        Operator::Mult => (" * ", TERM),
        Operator::MatMult => (" @ ", TERM),
        Operator::Div => (" / ", TERM),
        Operator::Mod => (" % ", TERM),
        Operator::LShift => (" << ", SHIFT),
        Operator::RShift => (" >> ", SHIFT),
        Operator::BitOr => (" | ", BOR),
        Operator::BitXor => (" ^ ", BXOR),
        Operator::BitAnd => (" & ", BAND),
        Operator::FloorDiv => (" // ", TERM),
        Operator::Pow => (" ** ", POWER),
    }
}

/// A comparison operator's text.
const fn comparison(op: CmpOp) -> &'static str {
    match op {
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
    }
}

#[cfg(test)]
mod tests {
    use frontend::ast::PyStr;

    use super::{bytes_repr, float_repr, str_repr};

    fn float(value: f64, add_dot_zero: bool) -> String {
        let mut out = String::new();
        float_repr(value, add_dot_zero, &mut out);
        out
    }

    #[test]
    fn floats_print_as_python_repr() {
        // Expected values from CPython 3.14.6's `repr(v)` and `repr(complex(0, v))`.
        for (value, repr, imag) in [
            (0.1, "0.1", "0.1"),
            (1e22, "1e+22", "1e+22"),
            (5e-324, "5e-324", "5e-324"),
            (
                f64::MAX,
                "1.7976931348623157e+308",
                "1.7976931348623157e+308",
            ),
            (123_456_789.0, "123456789.0", "123456789"),
            (1e15, "1000000000000000.0", "1000000000000000"),
            (0.000_123, "0.000123", "0.000123"),
            (100.0, "100.0", "100"),
            (2.5e-5, "2.5e-05", "2.5e-05"),
            (0.0, "0.0", "0"),
        ] {
            assert_eq!(float(value, true), repr);
            assert_eq!(float(value, false), imag);
        }
    }

    #[test]
    fn strings_and_bytes_print_as_python_repr() {
        let mut out = String::new();
        str_repr(
            PyStr::new("\u{0}\t\\\u{80}\u{a0}\u{ad}\u{378}\u{e0001}é😀"),
            &mut out,
        );
        assert_eq!(out, r"'\x00\t\\\x80\xa0\xad\u0378\U000e0001é😀'");
        out.clear();
        bytes_repr(b"\x7f\x80\xff\t\x00", &mut out);
        assert_eq!(out, r"b'\x7f\x80\xff\t\x00'");
    }
}
