//! Native-stack guard for the recursive passes over a source: the parser, the symbol table
//! and code generation stop with an error instead of overflowing the thread's stack.
//!
//! The embedder bounds the stack the passes may use for one compile with [`with_budget`]
//! (CPython's `MAXSTACK` parser limit and `Py_EnterRecursiveCall` in the compiler); outside
//! one, [`exhausted`] never answers true.

use std::cell::Cell;
use std::hint::black_box;

use crate::token::Span;
use crate::{SyntaxError, SyntaxErrorKind};

thread_local! {
    /// The address [`with_budget`] was entered at and the lowest address the passes may
    /// reach; `(0, 0)` outside [`with_budget`].
    static BOUNDS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

/// The current native stack address; stacks grow down on every supported target.
#[inline(always)]
fn position() -> usize {
    let marker = 0_u8;
    black_box(&raw const marker).addr()
}

/// Runs `body` with the passes limited to `budget` bytes of native stack below the caller.
pub fn with_budget<T>(budget: usize, body: impl FnOnce() -> T) -> T {
    let anchor = position();
    let saved = BOUNDS.replace((anchor, anchor.saturating_sub(budget)));
    let result = body();
    BOUNDS.set(saved);
    result
}

/// Whether the caller is past the limit [`with_budget`] set.
#[inline]
pub fn exhausted() -> bool {
    below(limit())
}

/// The lowest stack address the passes may reach (0 outside [`with_budget`]); a pass reads
/// it once when it starts and tests each level with [`below`].
#[inline]
pub fn limit() -> usize {
    BOUNDS.get().1
}

/// Whether the caller's stack position is past `limit` (from [`limit`]).
#[inline(always)]
pub fn below(limit: usize) -> bool {
    position() < limit
}

/// The `MemoryError` CPython's parser raises past `MAXSTACK` nested rules.
pub fn parser_overflow() -> SyntaxError {
    SyntaxError::new(
        SyntaxErrorKind::Memory,
        "Parser stack overflowed - Python source too complex to parse",
        0,
        Span::empty(0),
    )
    .without_source_text()
}

/// The `RecursionError` the symbol table and the compiler raise when [`exhausted`].
pub fn compile_overflow() -> SyntaxError {
    let used = BOUNDS.get().0.saturating_sub(position()) / 1024;
    SyntaxError::new(
        SyntaxErrorKind::Recursion,
        format!("Stack overflow (used {used} kB) during compilation"),
        0,
        Span::empty(0),
    )
    .without_source_text()
}

#[cfg(test)]
mod tests {
    use crate::ast::Mode;
    use crate::{SyntaxErrorKind, parse, symtable};

    const BUDGET: usize = 256 * 1024;

    #[test]
    fn deep_unary_chain_is_a_memory_error() {
        let source = format!("{}1", "-".repeat(100_000));
        let error = super::with_budget(BUDGET, || parse::parse(&source, Mode::Expression))
            .expect_err("nested past the budget");
        assert_eq!(error.kind, SyntaxErrorKind::Memory);
        assert_eq!(
            &*error.message,
            "Parser stack overflowed - Python source too complex to parse"
        );
    }

    #[test]
    fn deep_attribute_chain_is_a_recursion_error() {
        let source = format!("a{}", ".b".repeat(100_000));
        let error = super::with_budget(BUDGET, || {
            let mut ast = parse::parse(&source, Mode::Expression)?;
            symtable::build(&mut ast).map(drop)
        })
        .expect_err("nested past the budget");
        assert_eq!(error.kind, SyntaxErrorKind::Recursion);
        assert!(error.message.ends_with("kB) during compilation"));
    }

    #[test]
    fn shallow_source_is_unaffected() {
        let source = format!("{}1", "-".repeat(100));
        assert!(super::with_budget(BUDGET, || parse::parse(&source, Mode::Expression)).is_ok());
        assert!(!super::exhausted());
    }
}
