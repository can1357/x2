//! `html.entities`, ported (docs/roadmap/stdlib-in-rust.md; ADR 0217): the source's dict
//! displays are static tables (`html_entities/tables.rs`, generated from the pinned module by
//! `html_entities/generate.py`), and its loop deriving `codepoint2name` and `entitydefs` from
//! `name2codepoint` runs here in the same order. The four dicts hold the same items in the
//! same order as the source's; one name string is shared by all three dicts that hold it, as
//! the source's loop shares its keys.

use objects::{PyResult, dict, string};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{bind, str_list};

mod tables;

/// The `html.entities` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "html.entities",
    doc: Some("HTML character entity references."),
    imports: &[],
    natives: &[],
    exec,
};

/// `__all__`.
const ALL: [&str; 4] = ["html5", "name2codepoint", "codepoint2name", "entitydefs"];

/// Builds `html.entities` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;

    let names = dict::with_capacity(&mut vm.rt, tables::NAME2CODEPOINT.len())?;
    bind(vm, namespace, "name2codepoint", names.value(&vm.rt))?;
    for &(name, codepoint) in &tables::NAME2CODEPOINT {
        let key = string::from_str(&mut vm.rt, name)?;
        let value = Value::int(i64::from(codepoint)).expect("code points are small ints");
        dict::setitem(&mut vm.rt, names, key, value)?;
    }

    let html5 = dict::with_capacity(&mut vm.rt, tables::HTML5.len())?;
    bind(vm, namespace, "html5", html5.value(&vm.rt))?;
    for &(name, text) in &tables::HTML5 {
        let key = string::from_str(&mut vm.rt, name)?;
        let value = string::from_str(&mut vm.rt, text)?;
        dict::setitem(&mut vm.rt, html5, key, value)?;
    }

    // for (name, codepoint) in name2codepoint.items():
    //     codepoint2name[codepoint] = name
    //     entitydefs[name] = chr(codepoint)
    let codepoints = dict::with_capacity(&mut vm.rt, tables::NAME2CODEPOINT.len())?;
    bind(vm, namespace, "codepoint2name", codepoints.value(&vm.rt))?;
    let entitydefs = dict::with_capacity(&mut vm.rt, tables::NAME2CODEPOINT.len())?;
    bind(vm, namespace, "entitydefs", entitydefs.value(&vm.rt))?;
    let mut cursor = 0;
    while let Some((name, codepoint)) = dict::next_item(names, &mut cursor) {
        dict::setitem(&mut vm.rt, codepoints, codepoint, name)?;
        let code = u32::try_from(codepoint.as_int()).expect("a code point");
        let character = string::from_code_points(&mut vm.rt, &[code])?;
        dict::setitem(&mut vm.rt, entitydefs, name, character)?;
    }
    Ok(())
}
