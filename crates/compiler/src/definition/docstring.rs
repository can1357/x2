//! Docstrings as CPython 3.13+ stores them: tabs expanded and indentation removed
//! (`_PyCompile_CleanDoc`), so `__doc__` differs from the literal in the source.

use frontend::ast::{ConstId, Constant as Literal, PyStr, PyString};

use crate::code::{ConstIdx, Constant};
use crate::driver::Compiler;

const TAB: u32 = 0x09;
const NEWLINE: u32 = 0x0a;
const RETURN: u32 = 0x0d;
const TAB_SIZE: usize = 8;

/// The pool constant of docstring literal `value`, cleaned as CPython stores it.
pub fn doc_constant(cx: &mut Compiler<'_>, value: ConstId) -> ConstIdx {
    let Literal::Str(text) = cx.ast.constant(value) else {
        panic!("a docstring is a str literal");
    };
    cx.emit().constant(Constant::Str(clean(text)))
}

/// `_PyCompile_CleanDoc`: expands tabs, strips the first line's leading spaces and the
/// common leading spaces of the lines after it (lines of only spaces do not count).
pub(crate) fn clean(text: PyStr<'_>) -> PyString {
    // ASCII tabs, spaces and newlines cannot occur inside a multibyte code point,
    // even for lone surrogates. Keep all other bytes in their original encoding.
    let expanded;
    let doc = if text.as_bytes().contains(&b'\t') {
        expanded = expand_tabs(text);
        expanded.as_py_str()
    } else {
        text
    };
    let mut lines = doc.split_inclusive_ascii(b'\n');
    let Some(first) = lines.next() else { return PyString::new() };
    let first_indent = leading_spaces(first);
    let margin = lines.clone().filter_map(|line| {
        let indent = leading_spaces(line);
        line.as_bytes().get(indent).is_some_and(|&b| b != b'\n').then_some(indent)
    }).min().unwrap_or(0);
    let mut cleaned = PyString::with_capacity(doc.as_bytes().len() - first_indent);
    if margin == 0 {
        cleaned.push_py_str(doc.suffix(first_indent));
    } else {
        cleaned.push_py_str(first.suffix(first_indent));
        for line in lines {
            cleaned.push_py_str(line.suffix(leading_spaces(line).min(margin)));
        }
    }
    cleaned
}

/// The number of spaces `line` starts with.
fn leading_spaces(line: PyStr<'_>) -> usize {
    line.as_bytes().iter().take_while(|&&b| b == b' ').count()
}

/// `str.expandtabs()`: tab stops every eight columns, columns restart after `\n` and `\r`.
fn expand_tabs(text: PyStr<'_>) -> PyString {
    let mut expanded = PyString::with_capacity(text.as_bytes().len());
    let mut column = 0;
    for unit in text.code_points() {
        match unit {
            TAB => {
                let width = TAB_SIZE - column % TAB_SIZE;
                expanded.push_str(&"        "[..width]);
                column += width;
            }
            NEWLINE | RETURN => {
                expanded.push_code_point(unit);
                column = 0;
            }
            _ => {
                expanded.push_code_point(unit);
                column += 1;
            }
        }
    }
    expanded
}

#[cfg(test)]
mod tests {
    use frontend::ast::PyStr;

    use super::clean;

    #[test]
    fn cleaning_matches_cpython() {
        // Expected values from CPython 3.14.6's `f.__doc__`.
        for (doc, cleaned) in [
            ("x", "x"),
            ("\n  a\n  b", "\na\nb"),
            ("   ", ""),
            ("a\n\n  b\n", "a\n\nb\n"),
            ("åβ\tx\n  例", "åβ      x\n例"),
            ("  a\r\n\t b\n   c", "a\r\n      b\nc"),
            ("\t\tx\n\ty", "x\ny"),
            (
                "  first\n    second\n\tthird\n    ",
                "first\nsecond\n    third\n",
            ),
        ] {
            assert_eq!(
                clean(PyStr::new(doc)).as_py_str().as_str(),
                Some(cleaned),
                "{doc:?}"
            );
        }
    }
}
