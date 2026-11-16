//! Docstrings as CPython 3.13+ stores them: tabs expanded and indentation removed
//! (`_PyCompile_CleanDoc`), so `__doc__` differs from the literal in the source.

use std::iter;

use frontend::ast::{ConstId, Constant as Literal, PyStr, PyString};

use crate::code::{ConstIdx, Constant};
use crate::driver::Compiler;

const TAB: u32 = 0x09;
const NEWLINE: u32 = 0x0a;
const RETURN: u32 = 0x0d;
const SPACE: u32 = 0x20;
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
fn clean(text: PyStr<'_>) -> PyString {
    let doc = expand_tabs(text);
    let mut lines = doc.split_inclusive(|&unit| unit == NEWLINE);
    let first = lines.next().unwrap_or_default();
    let margin = lines
        .clone()
        .filter_map(|line| {
            let indent = leading_spaces(line);
            line.get(indent)
                .is_some_and(|&unit| unit != NEWLINE)
                .then_some(indent)
        })
        .min()
        .unwrap_or(0);
    let mut cleaned = PyString::new();
    let mut push = |units: &[u32]| units.iter().for_each(|&unit| cleaned.push_code_point(unit));
    push(&first[leading_spaces(first)..]);
    for line in lines {
        push(&line[leading_spaces(line).min(margin)..]);
    }
    cleaned
}

/// The number of spaces `line` starts with.
fn leading_spaces(line: &[u32]) -> usize {
    line.iter().take_while(|&&unit| unit == SPACE).count()
}

/// `str.expandtabs()`: tab stops every eight columns, columns restart after `\n` and `\r`.
fn expand_tabs(text: PyStr<'_>) -> Vec<u32> {
    let mut expanded = Vec::new();
    let mut column = 0;
    for unit in text.code_points() {
        match unit {
            TAB => {
                let width = TAB_SIZE - column % TAB_SIZE;
                expanded.extend(iter::repeat_n(SPACE, width));
                column += width;
            }
            NEWLINE | RETURN => {
                expanded.push(unit);
                column = 0;
            }
            _ => {
                expanded.push(unit);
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
