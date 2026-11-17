//! The docstrings and text signatures of x2's native types (`__doc__`,
//! `__text_signature__`), split from the raw docstrings CPython 3.15.2 has for them
//! ([`super::builtin_docs`]).

use crate::layout::Gc;
use crate::typeobj::{Type, TypeFlags};

use super::builtin_docs::{self, TypeEntry};
use super::metatype::{doc_without_signature, text_signature};

/// A native type's documentation.
#[derive(Clone, Copy, Debug)]
pub struct TypeDoc {
    /// `__doc__`, without the signature header; `None` when the body is empty.
    pub doc: Option<&'static str>,
    /// `__text_signature__`.
    pub signature: Option<&'static str>,
}

/// The documentation CPython 3.15.2 gives the native type `ty`.
///
/// `None` for heap types, for types the generated table does not cover and for types
/// CPython leaves undocumented (their `__doc__` comes from the namespace, as with a NULL
/// `tp_doc`).
pub fn native_type_doc(ty: Gc<Type>) -> Option<TypeDoc> {
    if ty.has_flags(TypeFlags::HEAP_TYPE) {
        return None;
    }
    let name = ty.display_name().to_string();
    let Some(TypeEntry::Documented(raw)) = builtin_docs::type_doc(&name) else {
        return None;
    };
    let doc = doc_without_signature(&name, raw);
    Some(TypeDoc {
        doc: (!doc.is_empty()).then_some(doc),
        signature: text_signature(&name, raw),
    })
}
