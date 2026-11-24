//! Definitions (codegen.md Part 3, P3): functions, lambdas, closures, comprehensions and
//! generator expressions, classes, type parameters and type aliases, annotations and
//! docstrings.
//!
//! - `function`: `def`, `async def` (decorators, defaults, generic functions) and `lambda`.
//! - `class`: `class` through `__build_class__`, the class-body protocol, generic classes.
//! - `comprehension`: inlined (PEP 709) and nested comprehensions, generator expressions.
//! - `annotate`: `__annotate__` functions (PEP 649/749), the module prelude, the
//!   `from __future__ import annotations` stores and the `format` check.
//! - `type_params`: PEP 695/696 type parameters, their lazily evaluated units, `type` aliases.
//! - `namespace`: the namespace-protocol names (`__module__`, `__doc__`, …).
//! - `docstring`: docstrings cleaned as CPython stores them.
//! - `unparse`: annotation source text under `from __future__ import annotations`.

mod annotate;
mod class;
mod comprehension;
mod docstring;
mod function;
mod namespace;
mod type_params;
mod unparse;

pub use annotate::{annotations_prelude, future_annotation};
pub use class::class_def;
pub use comprehension::{comprehension, try_count_list};
pub use docstring::doc_constant;
pub(crate) use docstring::clean;
pub use function::{function_def, lambda};
pub use type_params::type_alias;
