//! `#[native]`: one attribute that exposes Rust to x2's Python and JavaScript runtimes.
//!
//! The attribute goes on a function, a struct, or an inherent impl block. `vm::binding`
//! documents the surface and holds the runtime half. Generated code targets x2's own
//! native call window (`MethodDef`), never a foreign ABI.

mod bind;
mod class;
mod derive_return;
mod function;
mod open;
mod open_py;
mod options;
mod payload;
mod scalar;
mod schema;

use proc_macro::TokenStream;
use proc_macro2::TokenStream as Tokens;
use quote::quote;
use syn::{DeriveInput, Error, Item, parse_macro_input};

/// Exposes a Rust item to Python and JavaScript; `vm::binding` has the full contract.
///
/// - **`fn`** generates `name::PY` and `name::JS` method definitions. Arguments:
///   `py`/`js` (optionally `= "name"`) select and rename exports, `validate` checks
///   arguments without running guest conversions (`coerce` is the default), and `pure`
///   declares a scalar body that bytecode and compiled code may call unboxed.
/// - **`struct`** makes the type a native payload whose GC tracing follows its fields, and
///   records the class identity: `module = "..."`, `name = "..."`, the doc comment.
/// - **`impl`** exports every function of the block and generates the classes `Type::PY`
///   and `Type::JS`. `&self` functions are methods, the others static; `#[constructor]`,
///   `#[getter]` and `#[setter]` mark the remaining roles, and `#[native(...)]` on a
///   function overrides its names or conversion policy. `open` with `js` or `py` makes a
///   heap class without a payload instead (ADR 0200, ADR 0218).
///
/// Naming `py` or `js` exports to the named languages only; naming neither exports to
/// both. JavaScript names default to the camelCase form of the Rust name.
#[proc_macro_attribute]
pub fn native(options: TokenStream, input: TokenStream) -> TokenStream {
    let options = options.into();
    let expanded = match parse_macro_input!(input as Item) {
        Item::Fn(item) => function::expand(options, &item),
        Item::Struct(item) => class::payload(options, item),
        Item::Impl(item) => class::methods(options, item),
        other => Err(Error::new_spanned(
            other,
            "`#[native]` applies to a function, a struct, or an inherent impl block",
        )),
    };
    expanded.unwrap_or_else(Error::into_compile_error).into()
}

/// Derives `vm::binding::IntoReturn<L>` for a plain report struct with named fields,
/// building a Python `dict` or JavaScript plain object with camelCase keys.
///
/// Field attributes: `#[native(rename = "...")]` overrides the key name; `#[native(skip)]`
/// omits the field.
#[proc_macro_derive(IntoReturn, attributes(native))]
pub fn derive_into_return(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    derive_return::expand(&input)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

/// How a guest argument becomes a Rust value.
#[derive(Clone, Copy)]
enum Policy {
    /// The language's own conversions, which may run guest code.
    Coerce,
    /// A representation and range check that never runs guest code.
    Validate,
}

/// A guest language an item is exported to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Language {
    Python,
    JavaScript,
}

impl Language {
    /// The `vm::binding` marker type selecting this language's conversions.
    fn marker(self) -> Tokens {
        match self {
            Self::Python => quote!(::vm::binding::Python),
            Self::JavaScript => quote!(::vm::binding::JavaScript),
        }
    }
}
