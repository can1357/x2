//! `enum`, ported to Rust (docs/roadmap/stdlib-in-rust.md, P1 item 4; ADR 0217).
//!
//! The module is built in the order `enum.py` builds it. Its classes are
//! `#[native(py, open)]` classes ([`vm::binding::PyOpenClass`]), made by their metaclass
//! as the class statements make them: `EnumType` is a `type` subclass whose `__prepare__`
//! returns an `EnumDict`, `Enum` and its subclasses are created through
//! `EnumType.__new__`, and `_proto_member.__set_name__` creates each member while
//! `type.__new__` runs, so a class body's `__new__`, `__init__`, `_missing_`,
//! `_generate_next_value_`, `_ignore_`, `_order_`, mixins and descriptors are called in the
//! source's order. The natives read the module's globals (`Flag`, `EJECT`, `auto`, ...) at
//! call time, from the namespace the port last executed.
//!
//! What stays Python is in `enum_/members.py`, compiled at build time with the source's line
//! numbers: the generator functions (`EnumType.__iter__`, `__reversed__`, `Flag.__iter__`,
//! `_iter_member_by_value_`, `_iter_member_by_def_`, `_iter_bits_lsb`), the functions classes
//! adopt as methods (`pickle_by_global_name`, `pickle_by_enum_name`, the `global_*` reprs,
//! `_dataclass_repr`), and the rarely used rest (`_create_`, `_convert_`, `__signature__`,
//! `verify`, `unique`, `bin`, `show_flag_values`, `_test_simple_enum`, `_old_convert_` and
//! the private predicates the module exports). `EnumType` and `Flag` of the members file are
//! holders: the Rust classes take those methods from them.

mod basic;
mod dict;
mod enums;
mod flag;
mod meta;
mod simple;
mod support;

use objects::dict::Dict;
use objects::{Gc, PyResult, descr, intern, list, string};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::members;

/// The `enum` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "enum",
    doc: None,
    imports: &[],
    natives: &[],
    exec,
};

/// `enum.__all__`.
const ALL: [&str; 32] = [
    "EnumType",
    "EnumMeta",
    "EnumDict",
    "Enum",
    "IntEnum",
    "StrEnum",
    "Flag",
    "IntFlag",
    "ReprEnum",
    "auto",
    "unique",
    "property",
    "verify",
    "member",
    "nonmember",
    "FlagBoundary",
    "STRICT",
    "CONFORM",
    "EJECT",
    "KEEP",
    "global_flag_repr",
    "global_enum_repr",
    "global_str",
    "global_enum",
    "EnumCheck",
    "CONTINUOUS",
    "NAMED_FLAGS",
    "UNIQUE",
    "pickle_by_global_name",
    "pickle_by_enum_name",
    "show_flag_values",
    "bin",
];

/// The module's names in the order the source binds them: each is bound to `None` first
/// (unless a reload keeps a value), so the namespace lists them as the source's does.
const ORDER: [&str; 55] = [
    "sys",
    "bltns",
    "MappingProxyType",
    "DynamicClassAttribute",
    "__all__",
    "Enum",
    "Flag",
    "EJECT",
    "ReprEnum",
    "nonmember",
    "member",
    "_is_descriptor",
    "_is_dunder",
    "_is_sunder",
    "_is_internal_class",
    "_is_private",
    "_is_single_bit",
    "_make_class_unpicklable",
    "_iter_bits_lsb",
    "show_flag_values",
    "bin",
    "_not_given",
    "_auto_null",
    "auto",
    "property",
    "_proto_member",
    "EnumDict",
    "_EnumDict",
    "EnumType",
    "EnumMeta",
    "IntEnum",
    "StrEnum",
    "pickle_by_global_name",
    "_reduce_ex_by_global_name",
    "pickle_by_enum_name",
    "FlagBoundary",
    "STRICT",
    "CONFORM",
    "KEEP",
    "IntFlag",
    "_high_bit",
    "unique",
    "_dataclass_repr",
    "global_enum_repr",
    "global_flag_repr",
    "global_str",
    "global_enum",
    "_simple_enum",
    "EnumCheck",
    "CONTINUOUS",
    "NAMED_FLAGS",
    "UNIQUE",
    "verify",
    "_test_simple_enum",
    "_old_convert_",
];

/// Builds `enum` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    vm.set_state(&support::NAMESPACE, namespace.value(&vm.rt));
    for name in ORDER {
        let key = intern::intern_static(&mut vm.rt, name)?;
        if objects::dict::lookup(&mut vm.rt, namespace, key)?.is_none() {
            objects::dict::setitem(&mut vm.rt, namespace, key, Value::NONE)?;
        }
    }
    // import sys
    // import builtins as bltns
    // from types import MappingProxyType, DynamicClassAttribute
    let sys = import(vm, "sys")?;
    bind(vm, namespace, "sys", sys)?;
    let builtins = import(vm, "builtins")?;
    bind(vm, namespace, "bltns", builtins)?;
    let types = import(vm, "types")?;
    for name in ["MappingProxyType", "DynamicClassAttribute"] {
        let key = intern::intern_static(&mut vm.rt, name)?;
        let value = objects::attribute::getattr(&mut vm.rt, types, key)?;
        bind(vm, namespace, name, value)?;
    }
    let mut names = Vec::with_capacity(ALL.len());
    for name in ALL {
        names.push(string::from_str(&mut vm.rt, name)?);
    }
    let all = list::from_slice(&mut vm.rt, &names)?;
    bind(vm, namespace, "__all__", all)?;
    // Dummy value for Enum and Flag as there are explicit checks for them
    // before they have been created.
    for name in ["Enum", "Flag", "EJECT", "ReprEnum"] {
        bind(vm, namespace, name, Value::NONE)?;
    }
    create(vm, namespace, "nonmember", basic::NonMember::PY)?;
    create(vm, namespace, "member", basic::Member::PY)?;
    members::instantiate(vm, target, &members::ENUM_)?;
    // The holders of the members file leave the namespace until the Rust classes of their
    // names are made.
    let holders = objects::dict::new(&mut vm.rt)?;
    let held = Gc::<Dict>::exact(holders).expect("a new dict");
    for name in ["EnumType", "Flag", "EnumCheck"] {
        let key = intern::intern_static(&mut vm.rt, name)?;
        let holder = objects::dict::lookup(&mut vm.rt, namespace, key)?.unwrap_or(Value::NONE);
        objects::dict::setitem(&mut vm.rt, held, key, holder)?;
        objects::dict::setitem(&mut vm.rt, namespace, key, Value::NONE)?;
    }
    vm.set_state(&support::HOLDERS, holders);
    let not_given = basic::NotGiven::PY.create(vm)?;
    let not_given = objects::call::call(&mut vm.rt, not_given, &[], Value::NONE)?;
    bind(vm, namespace, "_not_given", not_given)?;
    vm.set_state(&support::NOT_GIVEN, not_given);
    let auto_null = basic::AutoNull::PY.create(vm)?;
    let auto_null = objects::call::call(&mut vm.rt, auto_null, &[], Value::NONE)?;
    bind(vm, namespace, "_auto_null", auto_null)?;
    vm.set_state(&support::AUTO_NULL, auto_null);
    create(vm, namespace, "auto", basic::Auto::PY)?;
    create(vm, namespace, "property", basic::Property::PY)?;
    create(vm, namespace, "_proto_member", basic::ProtoMember::PY)?;
    let enum_dict = create(vm, namespace, "EnumDict", dict::EnumDict::PY)?;
    bind(vm, namespace, "_EnumDict", enum_dict)?;
    let enum_type = create(vm, namespace, "EnumType", meta::EnumType::PY)?;
    bind(vm, namespace, "EnumMeta", enum_type)?;
    create(vm, namespace, "Enum", enums::Enum::PY)?;
    create(vm, namespace, "ReprEnum", enums::ReprEnum::PY)?;
    create(vm, namespace, "IntEnum", enums::IntEnum::PY)?;
    let str_enum = create(vm, namespace, "StrEnum", enums::StrEnum::PY)?;
    let key = intern::intern_static(&mut vm.rt, "pickle_by_global_name")?;
    let by_global_name = objects::dict::lookup(&mut vm.rt, namespace, key)?.unwrap_or(Value::NONE);
    bind(vm, namespace, "_reduce_ex_by_global_name", by_global_name)?;
    let boundary = create(vm, namespace, "FlagBoundary", enums::FlagBoundary::PY)?;
    // STRICT, CONFORM, EJECT, KEEP = FlagBoundary
    let [strict, conform, eject, keep] = support::unpack::<4>(&mut vm.rt, boundary)?;
    for (name, value) in [("STRICT", strict), ("CONFORM", conform), ("EJECT", eject), ("KEEP", keep)] {
        bind(vm, namespace, name, value)?;
    }
    // class Flag(Enum, boundary=STRICT) and class IntFlag(int, ReprEnum, Flag, boundary=KEEP):
    // the boundary is the class's `_boundary_`, which creation left in the same place.
    let flag = create(vm, namespace, "Flag", flag::Flag::PY)?;
    support::set(&mut vm.rt, flag, &support::BOUNDARY, strict)?;
    let int_flag = create(vm, namespace, "IntFlag", flag::IntFlag::PY)?;
    support::set(&mut vm.rt, int_flag, &support::BOUNDARY, keep)?;
    let module = target.module;
    let simple_enum = descr::new_native_function(&mut vm.rt, &simple::SIMPLE_ENUM, module)?;
    bind(vm, namespace, "_simple_enum", simple_enum)?;
    // @_simple_enum(StrEnum)
    // class EnumCheck: ...
    let decorator = objects::call::call(&mut vm.rt, simple_enum, &[str_enum], Value::NONE)?;
    let holder = support::holder(&mut vm.rt, &ENUM_CHECK)?;
    let check = objects::call::call(&mut vm.rt, decorator, &[holder], Value::NONE)?;
    bind(vm, namespace, "EnumCheck", check)?;
    // CONTINUOUS, NAMED_FLAGS, UNIQUE = EnumCheck
    let [continuous, named_flags, unique] = support::unpack::<3>(&mut vm.rt, check)?;
    for (name, value) in [("CONTINUOUS", continuous), ("NAMED_FLAGS", named_flags), ("UNIQUE", unique)] {
        bind(vm, namespace, name, value)?;
    }
    Ok(())
}

static ENUM_CHECK: vm::binding::Name = vm::binding::Name::new("EnumCheck");

/// `import name`, the module.
fn import(vm: &mut VmThread, name: &'static str) -> PyResult<Value> {
    let name = intern::intern_static(&mut vm.rt, name)?;
    vm::import::import_module(vm, name)
}

/// Binds the global `name`.
fn bind(vm: &mut VmThread, namespace: Gc<Dict>, name: &'static str, value: Value) -> PyResult<()> {
    let key = intern::intern_static(&mut vm.rt, name)?;
    objects::dict::setitem(&mut vm.rt, namespace, key, value)
}

/// Makes `class` and binds it as `name`.
fn create(
    vm: &mut VmThread,
    namespace: Gc<Dict>,
    name: &'static str,
    class: &'static vm::binding::PyOpenClass,
) -> PyResult<Value> {
    let made = class.create(vm)?;
    bind(vm, namespace, name, made)?;
    Ok(made)
}
