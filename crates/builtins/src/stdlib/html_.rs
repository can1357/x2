//! `html`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.1; ADR 0217): `escape`,
//! `_replace_charref` and `unescape` are the members file `html_/members.py`; the imports,
//! `__all__`, the `_invalid_charrefs` dict, the `_invalid_codepoints` set and the compiled
//! `_charref` pattern are made in Rust, in the source's order.

use objects::set::{self, Set};
use objects::{Gc, PyResult, dict, string};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, call, import, members, reserve, str_list};

/// The `html` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "html",
    doc: Some("\nGeneral functions for HTML manipulation.\n"),
    imports: &[],
    exec,
};

/// The module's names in the order the source binds them after `from html.entities import
/// html5 as _html5` (whose import binds the submodule as `entities` first).
const ORDER: [&str; 8] = [
    "_html5",
    "__all__",
    "escape",
    "_invalid_charrefs",
    "_invalid_codepoints",
    "_replace_charref",
    "_charref",
    "unescape",
];

/// `__all__`.
const ALL: [&str; 2] = ["escape", "unescape"];

/// `_invalid_charrefs`, in the display's order.
const INVALID_CHARREFS: [(u32, char); 34] = [
    (0x00, '\u{fffd}'),
    (0x0d, '\r'),
    (0x80, '\u{20ac}'),
    (0x81, '\u{81}'),
    (0x82, '\u{201a}'),
    (0x83, '\u{0192}'),
    (0x84, '\u{201e}'),
    (0x85, '\u{2026}'),
    (0x86, '\u{2020}'),
    (0x87, '\u{2021}'),
    (0x88, '\u{02c6}'),
    (0x89, '\u{2030}'),
    (0x8a, '\u{0160}'),
    (0x8b, '\u{2039}'),
    (0x8c, '\u{0152}'),
    (0x8d, '\u{8d}'),
    (0x8e, '\u{017d}'),
    (0x8f, '\u{8f}'),
    (0x90, '\u{90}'),
    (0x91, '\u{2018}'),
    (0x92, '\u{2019}'),
    (0x93, '\u{201c}'),
    (0x94, '\u{201d}'),
    (0x95, '\u{2022}'),
    (0x96, '\u{2013}'),
    (0x97, '\u{2014}'),
    (0x98, '\u{02dc}'),
    (0x99, '\u{2122}'),
    (0x9a, '\u{0161}'),
    (0x9b, '\u{203a}'),
    (0x9c, '\u{0153}'),
    (0x9d, '\u{9d}'),
    (0x9e, '\u{017e}'),
    (0x9f, '\u{0178}'),
];

/// The ranges of `_invalid_codepoints`, in the display's order: 0x1–0x8, 0xE–0x1F,
/// 0x7F–0x9F, 0xFDD0–0xFDEF, then 0xB and the last two code points of every plane.
const INVALID_RANGES: [(u32, u32); 4] = [(0x1, 0x8), (0xe, 0x1f), (0x7f, 0x9f), (0xfdd0, 0xfdef)];

/// `_charref`'s pattern.
const CHARREF: &str = "&(#[0-9]+;?|#[xX][0-9a-fA-F]+;?|[^\\t\\n\\f <&#;]{1,32};?)";

/// Builds `html` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    // import re as _re; from html.entities import html5 as _html5
    let re = import(vm, "re")?;
    bind(vm, namespace, "_re", re)?;
    let entities = import(vm, "html.entities")?;
    reserve(vm, namespace, &ORDER)?;
    let html5 = attr(vm, entities, "html5")?;
    bind(vm, namespace, "_html5", html5)?;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    members::instantiate(vm, target, &members::HTML_)?;

    let charrefs = dict::with_capacity(&mut vm.rt, INVALID_CHARREFS.len())?;
    for &(code, replacement) in &INVALID_CHARREFS {
        let key = Value::int(i64::from(code)).expect("a small int");
        let value = string::from_code_points(&mut vm.rt, &[u32::from(replacement)])?;
        dict::setitem(&mut vm.rt, charrefs, key, value)?;
    }
    bind(vm, namespace, "_invalid_charrefs", charrefs.value(&vm.rt))?;

    let codepoints = set::new(&mut vm.rt)?;
    bind(vm, namespace, "_invalid_codepoints", codepoints)?;
    let codepoints = Gc::<Set>::downcast(codepoints).expect("a new set");
    let mut add = |vm: &mut VmThread, code: u32| {
        let value = Value::int(i64::from(code)).expect("a small int");
        set::add(&mut vm.rt, codepoints, value)
    };
    for &(first, last) in &INVALID_RANGES {
        for code in first..=last {
            add(vm, code)?;
        }
    }
    add(vm, 0xb)?;
    for plane in 0..=0x10 {
        add(vm, (plane << 16) | 0xfffe)?;
        add(vm, (plane << 16) | 0xffff)?;
    }

    let compile = attr(vm, re, "compile")?;
    let pattern = string::from_str(&mut vm.rt, CHARREF)?;
    let charref = call(vm, compile, &[pattern])?;
    bind(vm, namespace, "_charref", charref)
}
