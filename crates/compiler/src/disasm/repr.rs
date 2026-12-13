//! Python literal representations with `ascii()` string escaping, and ASCII-safe metadata.

use std::fmt::{self, Write};

use frontend::ast::{IntLiteral, PyStr};

use crate::code::{CodeUnit, ConstIdx, Constant, FunctionInputs, FunctionSpec, Int, NameIdx};

/// A pool constant formatted in its owning unit's namespace.
pub(super) struct ConstantRepr<'a> {
    /// Unit supplying names and earlier constants.
    pub(super) code: &'a CodeUnit,
    /// Constant to render.
    pub(super) constant: &'a Constant,
}

impl fmt::Display for ConstantRepr<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.constant {
            Constant::None => f.write_str("None"),
            Constant::Ellipsis => f.write_str("Ellipsis"),
            Constant::Undefined => f.write_str("undefined"),
            Constant::Bool(value) => f.write_str(if *value { "True" } else { "False" }),
            Constant::Int(n) | Constant::BigInt(n) => {
                match n {
                    Int::Small(value) => write!(f, "{value}")?,
                    Int::Big { negative, magnitude } => {
                        if *negative {
                            f.write_char('-')?;
                        }
                        write!(f, "{}", IntLiteral::Big(magnitude))?;
                    }
                }
                if matches!(self.constant, Constant::BigInt(_)) { f.write_char('n') } else { Ok(()) }
            }
            Constant::Float(bits) if noncanonical_nan(*bits) => write!(f, "float_bits({bits:#x})"),
            Constant::Float(bits) => f.write_str(&float_repr(f64::from_bits(*bits))),
            Constant::Complex { real, imag } if noncanonical_nan(*real) || noncanonical_nan(*imag) => {
                write!(f, "complex_bits({real:#x}, {imag:#x})")
            }
            Constant::Complex { real, imag } => {
                write_complex(f, f64::from_bits(*real), f64::from_bits(*imag))
            }
            Constant::Str(text) => write_string(f, text.as_py_str()),
            Constant::Bytes(bytes) => write_bytes(f, bytes),
            Constant::Tuple(items) => {
                self.sequence(f, items, "(", if items.len() == 1 { ",)" } else { ")" })
            }
            Constant::FrozenSet(items) if items.is_empty() => f.write_str("frozenset()"),
            Constant::FrozenSet(items) => self.sequence(f, items, "frozenset({", "})"),
            Constant::Slice { start, stop, step } => {
                self.sequence(f, &[*start, *stop, *step], "slice(", ")")
            }
            Constant::Code(index) => write!(
                f,
                "<code {}>",
                Text(&self.code.children[*index as usize].qualname)
            ),
            Constant::Function(spec) => write!(f, "{spec}"),
            Constant::DictShape(keys) => self.sequence(f, keys, "dict_shape(", ")"),
            Constant::KwNames(names) => {
                f.write_str("kwnames(")?;
                self.names(f, names)?;
                f.write_char(')')
            }
            Constant::ClassPattern(pattern) => {
                write!(f, "pattern{{{}, (", pattern.positional)?;
                self.names(f, &pattern.keywords)?;
                if pattern.keywords.len() == 1 {
                    f.write_char(',')?;
                }
                f.write_str(")}")
            }
            Constant::Template(items) => self.sequence(f, items, "template(", ")"),
            Constant::Intrinsic(intrinsic) => write!(f, "intrinsic {intrinsic:?}"),
            Constant::Filename => f.write_str("co_filename"),
        }
    }
}

impl fmt::Display for FunctionSpec {
    /// `spec{INPUTS, base rN, cells N}`, as `x2 --dump=bc` prints `MAKE_FUNCTION` specs; with
    /// a shared environment `spec{base rN, cells N, env rS[LEN] at I J …}` (`at` and the
    /// target indices only with cells).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("spec{")?;
        let mut first = true;
        let mut remaining = self.inputs.bits();
        for (flag, name) in [
            (FunctionInputs::DEFAULTS, "DEFAULTS"),
            (FunctionInputs::KWDEFAULTS, "KWDEFAULTS"),
            (FunctionInputs::ANNOTATE, "ANNOTATE"),
            (FunctionInputs::TYPE_PARAMS, "TYPE_PARAMS"),
        ] {
            if self.inputs.contains(flag) {
                if !first {
                    f.write_char('|')?;
                }
                f.write_str(name)?;
                remaining &= !flag.bits();
                first = false;
            }
        }
        if remaining != 0 {
            if !first {
                f.write_char('|')?;
            }
            write!(f, "{remaining:#x}")?;
            first = false;
        }
        if !first {
            f.write_str(", ")?;
        }
        write!(f, "base r{}, cells {}", self.base, self.cells)?;
        if let Some(env) = &self.env {
            write!(f, ", env r{}[{}]", env.slot, env.len)?;
            for (index, target) in env.targets.iter().enumerate() {
                f.write_str(if index == 0 { " at " } else { " " })?;
                write!(f, "{target}")?;
            }
        }
        f.write_char('}')
    }
}

impl ConstantRepr<'_> {
    fn sequence(
        &self,
        f: &mut fmt::Formatter<'_>,
        items: &[ConstIdx],
        open: &str,
        close: &str,
    ) -> fmt::Result {
        f.write_str(open)?;
        for (i, item) in items.iter().enumerate() {
            if i != 0 {
                f.write_str(", ")?;
            }
            write!(
                f,
                "{}",
                Self {
                    code: self.code,
                    constant: &self.code.consts[item.index()]
                }
            )?;
        }
        f.write_str(close)
    }

    fn names(&self, f: &mut fmt::Formatter<'_>, names: &[NameIdx]) -> fmt::Result {
        for (i, &name) in names.iter().enumerate() {
            if i != 0 {
                f.write_str(", ")?;
            }
            write_string(f, PyStr::new(self.code.name(name)))?;
        }
        Ok(())
    }
}

/// Unquoted metadata escaped to keep the dump ASCII and distinguish text from listing delimiters.
pub struct Text<'a>(pub &'a str);

impl fmt::Display for Text<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let leading = self.0.len() - self.0.trim_start_matches(' ').len();
        let trailing = self.0.trim_end_matches(' ').len();
        for (offset, ch) in self.0.char_indices() {
            let point = u32::from(ch);
            if matches!(ch, '"' | '\'' | '(' | ')' | '+' | ',' | ';' | '=' | '@' | '[' | ']' | '{' | '|' | '}')
                || (ch == ' ' && (offset < leading || offset >= trailing))
            {
                write!(f, "\\x{point:02x}")?;
            } else {
                write_point(f, point, None)?;
            }
        }
        Ok(())
    }
}

fn write_string(f: &mut fmt::Formatter<'_>, text: PyStr<'_>) -> fmt::Result {
    let quote = quote_for(text.code_points());
    f.write_char(quote)?;
    for point in text.code_points() {
        write_point(f, point, Some(quote))?;
    }
    f.write_char(quote)
}

fn write_bytes(f: &mut fmt::Formatter<'_>, bytes: &[u8]) -> fmt::Result {
    f.write_char('b')?;
    let quote = quote_for(bytes.iter().copied().map(u32::from));
    f.write_char(quote)?;
    for &byte in bytes {
        write_point(f, u32::from(byte), Some(quote))?;
    }
    f.write_char(quote)
}

fn quote_for(points: impl Iterator<Item = u32>) -> char {
    let mut single = false;
    let mut double = false;
    for point in points {
        single |= point == u32::from('\'');
        double |= point == u32::from('"');
    }
    if single && !double { '"' } else { '\'' }
}

fn write_point(f: &mut fmt::Formatter<'_>, point: u32, quote: Option<char>) -> fmt::Result {
    match point {
        9 => f.write_str("\\t"),
        10 => f.write_str("\\n"),
        13 => f.write_str("\\r"),
        92 => f.write_str("\\\\"),
        32..=126 => {
            let ch = char::from_u32(point).expect("ASCII character");
            if quote == Some(ch) {
                f.write_char('\\')?;
            }
            f.write_char(ch)
        }
        0..=255 => write!(f, "\\x{point:02x}"),
        256..=65535 => write!(f, "\\u{point:04x}"),
        _ => write!(f, "\\U{point:08x}"),
    }
}

const fn noncanonical_nan(bits: u64) -> bool {
    f64::from_bits(bits).is_nan() && bits != f64::NAN.to_bits()
}

fn float_repr(value: f64) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-inf"
        } else {
            "inf"
        }
        .into();
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        }
        .into();
    }
    // Debug supplies the shortest digit count. Re-round with a precision to get
    // Python's ties-to-even choice rather than Rust's shortest-format tie choice.
    let shortest = format!("{value:?}");
    let mantissa = shortest.split('e').next().expect("float mantissa");
    let digits = mantissa
        .bytes()
        .filter(u8::is_ascii_digit)
        .skip_while(|&ch| ch == b'0');
    let mut significant = 0;
    for (index, digit) in digits.enumerate() {
        if digit != b'0' {
            significant = index + 1;
        }
    }
    let precision = significant - 1;
    let scientific = format!("{value:.precision$e}");
    let (mantissa, exponent) = scientific.split_once('e').expect("scientific float");
    let exponent: i32 = exponent.parse().expect("decimal exponent");
    let negative = mantissa.starts_with('-');
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if !(-4..16).contains(&exponent) {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        write!(
            out,
            "e{}{abs:02}",
            if exponent < 0 { '-' } else { '+' },
            abs = exponent.unsigned_abs()
        )
        .expect("writing to a String cannot fail");
    } else if exponent < 0 {
        out.push_str("0.");
        for _ in 0..(-exponent - 1) {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        let integral = exponent as usize + 1;
        if integral < digits.len() {
            out.push_str(&digits[..integral]);
            out.push('.');
            out.push_str(&digits[integral..]);
        } else {
            out.push_str(&digits);
            for _ in digits.len()..integral {
                out.push('0');
            }
            out.push_str(".0");
        }
    }
    out
}

fn complex_part(value: f64) -> String {
    let mut text = float_repr(value);
    if text.ends_with(".0") {
        text.truncate(text.len() - 2);
    }
    text
}

fn write_complex(f: &mut fmt::Formatter<'_>, real: f64, imag: f64) -> fmt::Result {
    if real == 0.0 && real.is_sign_positive() {
        return write!(f, "{}j", complex_part(imag));
    }
    let sign = if imag.is_sign_negative() && !imag.is_nan() {
        '-'
    } else {
        '+'
    };
    write!(
        f,
        "({}{}{}j)",
        complex_part(real),
        sign,
        complex_part(imag.abs())
    )
}

#[cfg(test)]
mod tests {
    use frontend::ast::{PyStr, PyString};

    use super::{ConstantRepr, float_repr, noncanonical_nan};
    use crate::code::{
        ClassPattern, CodeFlags, CodeUnit, ConstIdx, Constant, FunctionInputs, FunctionSpec, Int,
        Intrinsic, NameIdx, Sites,
    };

    fn unit() -> CodeUnit {
        CodeUnit {
            name: "f".into(),
            qualname: "outer.<locals>.f".into(),
            filename: "test.py".into(),
            first_line: 1,
            flags: CodeFlags::empty(),
            argcount: 0,
            posonly: 0,
            kwonly: 0,
            nlocals: 0,
            framesize: 0,
            code: Vec::new(),
            consts: Vec::new(),
            children: Vec::new(),
            names: vec!["a".into(), "b".into()],
            slot_names: Vec::new(),
            virtual_tuples: Vec::new(),
            membership: Vec::new(),
            cells: Vec::new(),
            sites: Sites::default(),
            exceptions: Vec::new(),
            positions: Vec::new(),
            loops: Vec::new(),
            docstring: None,
            live_tops: Vec::new(),
        }
    }

    fn repr(constant: &Constant) -> String {
        ConstantRepr {
            code: &unit(),
            constant,
        }
        .to_string()
    }

    #[test]
    fn singleton_and_integer_reprs() {
        for (constant, expected) in [
            (Constant::None, "None"),
            (Constant::Ellipsis, "Ellipsis"),
            (Constant::Undefined, "undefined"),
            (Constant::Bool(true), "True"),
            (Constant::Bool(false), "False"),
            (Constant::Int(Int::Small(i64::MIN)), "-9223372036854775808"),
            (
                Constant::Int(Int::Big {
                    negative: false,
                    magnitude: Box::new([0, 0, 1]),
                }),
                "18446744073709551616",
            ),
            (
                Constant::Int(Int::Big {
                    negative: true,
                    magnitude: Box::new([1, 0, 1]),
                }),
                "-18446744073709551617",
            ),
        ] {
            assert_eq!(repr(&constant), expected);
        }
    }

    #[test]
    fn float_reprs_use_python_thresholds_signs_and_shortest_digits() {
        for (value, expected) in [
            (f64::INFINITY, "inf"),
            (f64::NEG_INFINITY, "-inf"),
            (f64::NAN, "nan"),
            (-f64::NAN, "nan"),
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.0, "1.0"),
            (1e-4, "0.0001"),
            (1e-5, "1e-05"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (1e23, "1e+23"),
            (f64::from_bits(1), "5e-324"),
            (f64::MAX, "1.7976931348623157e+308"),
            (1.2345678901234567, "1.2345678901234567"),
            (1000000000000000100.0, "1.0000000000000001e+18"),
            (2.675, "2.675"),
        ] {
            assert_eq!(float_repr(value), expected);
            if !noncanonical_nan(value.to_bits()) {
                assert_eq!(repr(&Constant::float(value)), expected);
            }
        }
    }

    #[test]
    fn complex_reprs_preserve_signed_zero_and_nan_bits() {
        for (real, imag, expected) in [
            (0.0, 0.0, "0j"),
            (0.0, -0.0, "-0j"),
            (0.0, 1.0, "1j"),
            (-0.0, 0.0, "(-0+0j)"),
            (-0.0, -0.0, "(-0-0j)"),
            (1.0, -2.0, "(1-2j)"),
            (1e16, 1e-5, "(1e+16+1e-05j)"),
            (f64::INFINITY, f64::NEG_INFINITY, "(inf-infj)"),
            (f64::NAN, f64::NAN, "(nan+nanj)"),
            (0.0, f64::NAN, "nanj"),
            (0.0, -f64::NAN, "complex_bits(0x0, 0xfff8000000000000)"),
        ] {
            assert_eq!(repr(&Constant::complex(real, imag)), expected);
        }
    }

    #[test]
    fn string_quoting_controls_unicode_and_lone_surrogates() {
        for (text, expected) in [
            ("", "''"),
            ("'", "\"'\""),
            ("\"", "'\"'"),
            ("'\"", "'\\'\"'"),
            (
                "\\\t\n\r\x07\x08\x0b\x0c\x1b\x7f",
                "'\\\\\\t\\n\\r\\x07\\x08\\x0b\\x0c\\x1b\\x7f'",
            ),
            (
                "\u{85}\u{a0}é\u{2028}😀",
                "'\\x85\\xa0\\xe9\\u2028\\U0001f600'",
            ),
        ] {
            assert_eq!(repr(&Constant::str(PyStr::new(text))), expected);
        }
        let mut text = PyString::new();
        for point in [0xd800, 0xdc00, 0xffff, 0x10ffff] {
            text.push_code_point(point);
        }
        assert_eq!(
            repr(&Constant::Str(text)),
            "'\\ud800\\udc00\\uffff\\U0010ffff'"
        );
    }

    #[test]
    fn bytes_use_python_quotes_and_hex_escapes() {
        for (bytes, expected) in [
            (b"".as_slice(), "b''"),
            (b"'", "b\"'\""),
            (b"\"", "b'\"'"),
            (b"'\"", "b'\\'\"'"),
            (
                b"\0\t\n\r\\\x7f\x80\xff",
                "b'\\x00\\t\\n\\r\\\\\\x7f\\x80\\xff'",
            ),
        ] {
            assert_eq!(repr(&Constant::Bytes(bytes.into())), expected);
        }
    }

    #[test]
    fn nested_tuples_frozensets_and_private_descriptors() {
        let mut code = unit();
        code.children.push(unit());
        code.consts = vec![
            Constant::Int(Int::Small(1)),
            Constant::str(PyStr::new("a")),
            Constant::Tuple(Box::new([ConstIdx::new(0)])),
        ];
        for (constant, expected) in [
            (Constant::Tuple(Box::new([])), "()"),
            (
                Constant::Tuple(Box::new([ConstIdx::new(2), ConstIdx::new(1)])),
                "((1,), 'a')",
            ),
            (Constant::FrozenSet(Box::new([])), "frozenset()"),
            (
                Constant::FrozenSet(Box::new([ConstIdx::new(1), ConstIdx::new(0)])),
                "frozenset({'a', 1})",
            ),
            (Constant::Code(0), "<code outer.<locals>.f>"),
            (
                Constant::Function(FunctionSpec {
                    inputs: FunctionInputs::empty(),
                    base: 4,
                    cells: 1,
                    env: None,
                }),
                "spec{base r4, cells 1}",
            ),
            (
                Constant::Function(FunctionSpec {
                    inputs: FunctionInputs::empty(),
                    base: 4,
                    cells: 2,
                    env: Some(crate::code::EnvSpec { slot: 3, len: 7, targets: Box::new([5, 0]) }),
                }),
                "spec{base r4, cells 2, env r3[7] at 5 0}",
            ),
            (
                Constant::Function(FunctionSpec {
                    inputs: FunctionInputs::empty(),
                    base: 4,
                    cells: 0,
                    env: Some(crate::code::EnvSpec { slot: 3, len: 7, targets: Box::new([]) }),
                }),
                "spec{base r4, cells 0, env r3[7]}",
            ),
            (
                Constant::Function(FunctionSpec {
                    inputs: FunctionInputs::DEFAULTS
                        | FunctionInputs::KWDEFAULTS
                        | FunctionInputs::ANNOTATE
                        | FunctionInputs::TYPE_PARAMS,
                    base: 2,
                    cells: 0,
                    env: None,
                }),
                "spec{DEFAULTS|KWDEFAULTS|ANNOTATE|TYPE_PARAMS, base r2, cells 0}",
            ),
            (
                Constant::KwNames(Box::new([NameIdx::new(0), NameIdx::new(1)])),
                "kwnames('a', 'b')",
            ),
            (Constant::KwNames(Box::new([])), "kwnames()"),
            (
                Constant::ClassPattern(ClassPattern {
                    positional: 1,
                    keywords: Box::new([NameIdx::new(0)]),
                }),
                "pattern{1, ('a',)}",
            ),
            (
                Constant::Template(Box::new([ConstIdx::new(1)])),
                "template('a')",
            ),
            (
                Constant::Intrinsic(Intrinsic::TypeAlias),
                "intrinsic TypeAlias",
            ),
        ] {
            assert_eq!(
                ConstantRepr {
                    code: &code,
                    constant: &constant
                }
                .to_string(),
                expected
            );
        }
    }
}
