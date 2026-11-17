//! Values of the flag operands (`Role::Flags`) the compiler emits; the runtime decodes the same
//! values. `docs/contracts/codegen.md` Part 1 gives each opcode's semantics.

/// `MAKE_CELL` D: keep the slot's current value (a parameter) as the cell's contents.
///
/// Without it the new cell is empty.
pub const MAKE_CELL_KEEP: u32 = 1;

/// `RESUME` D at the start of resumable code: the first resumption, which must receive `None`.
pub const RESUME_START: u32 = 0;

/// `YIELD` C: a `yield` expression's own value.
pub const YIELD_VALUE: u32 = 0;
/// `YIELD` C: a value passed through from the delegate in `R[A-1]` (`await`, `yield from`).
pub const YIELD_DELEGATED: u32 = 1;

/// `RAISE` C bit: `R[A]` holds the exception (clear for a bare `raise`).
pub const RAISE_EXC: u32 = 1;
/// `RAISE` C bit: `R[B]` holds the cause (`raise … from …`).
pub const RAISE_CAUSE: u32 = 2;

/// `ASSERT_FAIL` D: no message; `A` is ignored.
pub const ASSERT_NO_MESSAGE: u32 = 1;

/// Conversion in `FORMAT_VALUE` X bits 0–1 and `BUILD_INTERPOLATION` C: none.
pub const CONVERSION_NONE: u32 = 0;
/// Conversion `!s`.
pub const CONVERSION_STR: u32 = 1;
/// Conversion `!r`.
pub const CONVERSION_REPR: u32 = 2;
/// Conversion `!a`.
pub const CONVERSION_ASCII: u32 = 3;
/// `FORMAT_VALUE` X bit 2: `R[C]` holds a format spec (else `C == B` and is ignored).
pub const FORMAT_HAS_SPEC: u32 = 4;

/// `LOAD_SUPER_ATTR`/`LOAD_SUPER_METHOD` X: `super()`, staged as `super`, `__class__`, the
/// first argument (a generic fallback calls `super` with no arguments).
pub const SUPER_ZERO_ARGS: u32 = 0;
/// `LOAD_SUPER_ATTR`/`LOAD_SUPER_METHOD` X: `super(C, obj)`, staged as `super`, `C`, `obj`.
pub const SUPER_TWO_ARGS: u32 = 1;

/// `IMPORT_NAME` C bits 0–1: an import the PEP 810 global mode (`-X lazy_imports`,
/// `sys.set_lazy_imports`, `__lazy_modules__`, the filter) may make lazy.
pub const IMPORT_PLAIN: u32 = 0;
/// `IMPORT_NAME` C bits 0–1: a `lazy import` or `lazy from … import` statement.
pub const IMPORT_LAZY: u32 = 1;
/// `IMPORT_NAME` C bits 0–1: always eager (inside a function or class body, a `try` body,
/// an `except` clause or an exceptional `finally` path, or `from … import *`).
pub const IMPORT_EAGER: u32 = 2;
/// Mask of the import mode in `IMPORT_NAME` C.
pub const IMPORT_MODE_MASK: u32 = 3;
/// Shift of the relative-import level in `IMPORT_NAME` C (`C = level << 2 | mode`).
pub const IMPORT_LEVEL_SHIFT: u32 = 2;
