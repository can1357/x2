//! Raw CPython docstrings, packed by `build_docs.rs`. Only integer string indices live in
//! the rows; the program loader need not rebase thousands of pointers before `main`.

include!(concat!(env!("OUT_DIR"), "/builtin_doc_index.rs"));
const TEXT: &str = include_str!(concat!(env!("OUT_DIR"), "/builtin_doc_text"));

#[inline]
fn bytes(id: u32) -> &'static [u8] {
    let i = id as usize;
    let start = if i == 0 { 0 } else { ENDS[i - 1] };
    &TEXT.as_bytes()[start as usize..ENDS[i] as usize]
}

fn text(id: u32) -> &'static str {
    // SAFETY: build_docs records endpoints only after appending a complete UTF-8 string.
    unsafe { std::str::from_utf8_unchecked(bytes(id)) }
}

/// What the table holds for a type it covers.
#[derive(Clone, Copy, Debug)]
pub enum TypeEntry {
    /// The type's raw docstring.
    Documented(&'static str),
    /// CPython leaves the type undocumented (NULL `tp_doc`).
    Undocumented,
}

/// `None` when the native type is not covered by the oracle.
pub fn type_doc(name: &str) -> Option<TypeEntry> {
    let i = TYPES.binary_search_by(|row| bytes(row[0]).cmp(name.as_bytes())).ok()?;
    Some(match TYPES[i][1] {
        u32::MAX => TypeEntry::Undocumented,
        id => TypeEntry::Documented(text(id)),
    })
}

fn lookup(table: &[[u32; 3]], owner: &str, key: &str) -> Option<&'static str> {
    let i = table.binary_search_by(|row| {
        bytes(row[0]).cmp(owner.as_bytes()).then_with(|| bytes(row[1]).cmp(key.as_bytes()))
    }).ok()?;
    Some(text(table[i][2]))
}

/// Raw docstring of a native type's own attribute.
pub fn attribute_doc(owner: &str, name: &str) -> Option<&'static str> {
    lookup(ATTRIBUTES, owner, name)
}

/// Raw docstring of a native module function (empty for known undocumented functions).
pub fn function_doc(module: &str, name: &str) -> Option<&'static str> {
    lookup(FUNCTIONS, module, name)
}
