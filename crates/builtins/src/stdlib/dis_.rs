//! `dis`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.25; ADR 0217).
//!
//! The module-level statements run in Rust in the source's order: the imports (`from opcode
//! import *` and the private tables), `__all__`, the opcode constants, `_all_opname`,
//! `_all_opmap` (with the source's leftover loop variables), `deoptmap`,
//! `COMPILER_FLAG_NAMES`, the namedtuples `Positions`, `_Instruction` (with its field docs)
//! and `_ExceptionTableEntryBase`, which the members' classes derive from, the width
//! constants, then `UNKNOWN`, `disco` and the source's `if __name__ == "__main__": main()`.
//! Every function and class is the source's, in `dis_/members.py`. Last, `_x2._install_dis`
//! puts the view of x2 code in (ADR 0094), as the import system does after `dis.py` runs.

use objects::list::List;
use objects::{Gc, PyResult, dict, list, number, string, tuple};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{
    Data, attr, bind, build, builtin, call, call_kw, import, lookup, members, module_name, reserve,
    star, str_list, take,
};

/// The `dis` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "dis",
    doc: Some("Disassembler of Python byte code into mnemonics."),
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 113] = [
    "sys",
    "types",
    "collections",
    "io",
    "cmp_op",
    "stack_effect",
    "hascompare",
    "opname",
    "opmap",
    "HAVE_ARGUMENT",
    "EXTENDED_ARG",
    "hasarg",
    "hasconst",
    "hasname",
    "hasjump",
    "hasjrel",
    "hasjabs",
    "hasfree",
    "haslocal",
    "hasexc",
    "_cache_format",
    "_inline_cache_entries",
    "_nb_ops",
    "_common_constants",
    "_intrinsic_1_descs",
    "_intrinsic_2_descs",
    "_special_method_names",
    "_specializations",
    "_specialized_opmap",
    "get_executor",
    "__all__",
    "_have_code",
    "CONVERT_VALUE",
    "SET_FUNCTION_ATTRIBUTE",
    "FUNCTION_ATTR_FLAGS",
    "ENTER_EXECUTOR",
    "IMPORT_NAME",
    "LOAD_GLOBAL",
    "LOAD_SMALL_INT",
    "BINARY_OP",
    "JUMP_BACKWARD",
    "FOR_ITER",
    "SEND",
    "LOAD_ATTR",
    "LOAD_SUPER_ATTR",
    "CALL_INTRINSIC_1",
    "CALL_INTRINSIC_2",
    "LOAD_COMMON_CONSTANT",
    "LOAD_SPECIAL",
    "LOAD_FAST_LOAD_FAST",
    "LOAD_FAST_BORROW_LOAD_FAST_BORROW",
    "STORE_FAST_LOAD_FAST",
    "STORE_FAST_STORE_FAST",
    "IS_OP",
    "CONTAINS_OP",
    "END_ASYNC_FOR",
    "CACHE",
    "_all_opname",
    "_all_opmap",
    "name",
    "op",
    "deoptmap",
    "_try_compile",
    "dis",
    "distb",
    "COMPILER_FLAG_NAMES",
    "pretty_flags",
    "_Unknown",
    "UNKNOWN",
    "_get_code_object",
    "_deoptop",
    "_get_code_array",
    "code_info",
    "_format_code_info",
    "show_code",
    "Positions",
    "_Instruction",
    "_ExceptionTableEntryBase",
    "_ExceptionTableEntry",
    "_OPNAME_WIDTH",
    "_OPARG_WIDTH",
    "_get_cache_size",
    "_get_jump_target",
    "Instruction",
    "Formatter",
    "ArgResolver",
    "get_instructions",
    "_get_const_value",
    "_get_const_info",
    "_get_name_info",
    "_parse_varint",
    "_parse_exception_table",
    "_is_backward_jump",
    "_get_instructions_bytes",
    "disassemble",
    "_disassemble_recursive",
    "_make_labels_map",
    "_NO_LINENO",
    "_get_lineno_width",
    "_get_positions_width",
    "_disassemble_bytes",
    "print_instructions",
    "_disassemble_str",
    "disco",
    "_INT_BITS",
    "_INT_OVERFLOW",
    "_unpack_opargs",
    "findlabels",
    "findlinestarts",
    "_find_imports",
    "_find_store_names",
    "Bytecode",
    "main",
];

/// The private names `from opcode import (...)` binds after `from opcode import *`.
const FROM_OPCODE: [&str; 10] = [
    "_cache_format",
    "_inline_cache_entries",
    "_nb_ops",
    "_common_constants",
    "_intrinsic_1_descs",
    "_intrinsic_2_descs",
    "_special_method_names",
    "_specializations",
    "_specialized_opmap",
    "__all__",
];

/// `__all__` before `opcode`'s names are added.
const ALL: [&str; 11] = [
    "code_info", "dis", "disassemble", "distb", "disco", "findlinestarts", "findlabels",
    "show_code", "get_instructions", "Instruction", "Bytecode",
];

/// The opcode constants bound before `FUNCTION_ATTR_FLAGS`.
const OPCODES_BEFORE: [&str; 2] = ["CONVERT_VALUE", "SET_FUNCTION_ATTRIBUTE"];

/// The opcode constants bound after `FUNCTION_ATTR_FLAGS`.
const OPCODES_AFTER: [&str; 22] = [
    "ENTER_EXECUTOR",
    "IMPORT_NAME",
    "LOAD_GLOBAL",
    "LOAD_SMALL_INT",
    "BINARY_OP",
    "JUMP_BACKWARD",
    "FOR_ITER",
    "SEND",
    "LOAD_ATTR",
    "LOAD_SUPER_ATTR",
    "CALL_INTRINSIC_1",
    "CALL_INTRINSIC_2",
    "LOAD_COMMON_CONSTANT",
    "LOAD_SPECIAL",
    "LOAD_FAST_LOAD_FAST",
    "LOAD_FAST_BORROW_LOAD_FAST_BORROW",
    "STORE_FAST_LOAD_FAST",
    "STORE_FAST_STORE_FAST",
    "IS_OP",
    "CONTAINS_OP",
    "END_ASYNC_FOR",
    "CACHE",
];

/// `FUNCTION_ATTR_FLAGS`.
static FUNCTION_ATTR_FLAGS: Data = Data::Tuple(&[
    Data::Str("defaults"), Data::Str("kwdefaults"), Data::Str("annotations"), Data::Str("closure"),
    Data::Str("annotate"),
]);

/// `COMPILER_FLAG_NAMES`.
static COMPILER_FLAG_NAMES: Data = Data::Dict(&[
    (Data::Int(1), Data::Str("OPTIMIZED")),
    (Data::Int(2), Data::Str("NEWLOCALS")),
    (Data::Int(4), Data::Str("VARARGS")),
    (Data::Int(8), Data::Str("VARKEYWORDS")),
    (Data::Int(16), Data::Str("NESTED")),
    (Data::Int(32), Data::Str("GENERATOR")),
    (Data::Int(64), Data::Str("NOFREE")),
    (Data::Int(128), Data::Str("COROUTINE")),
    (Data::Int(256), Data::Str("ITERABLE_COROUTINE")),
    (Data::Int(512), Data::Str("ASYNC_GENERATOR")),
    (Data::Int(0x400_0000), Data::Str("HAS_DOCSTRING")),
    (Data::Int(0x800_0000), Data::Str("METHOD")),
]);

/// `Positions`' fields.
static POSITIONS_FIELDS: Data = Data::List(&[
    Data::Str("lineno"), Data::Str("end_lineno"), Data::Str("col_offset"), Data::Str("end_col_offset"),
]);

/// `_Instruction`'s fields.
static INSTRUCTION_FIELDS: Data = Data::List(&[
    Data::Str("opname"), Data::Str("opcode"), Data::Str("arg"), Data::Str("argval"),
    Data::Str("argrepr"), Data::Str("offset"), Data::Str("start_offset"), Data::Str("starts_line"),
    Data::Str("line_number"), Data::Str("label"), Data::Str("positions"), Data::Str("cache_info"),
]);

/// The docs the source sets on `_Instruction`'s fields.
const INSTRUCTION_DOCS: [(&str, &str); 12] = [
    ("opname", "Human readable name for operation"),
    ("opcode", "Numeric code for operation"),
    ("arg", "Numeric argument to operation (if any), otherwise None"),
    ("argval", "Resolved arg value (if known), otherwise same as arg"),
    ("argrepr", "Human readable description of operation argument"),
    ("offset", "Start index of operation within bytecode sequence"),
    ("start_offset", "Start index of operation within bytecode sequence, including extended args if present; otherwise equal to Instruction.offset"),
    ("starts_line", "True if this opcode starts a source line, otherwise False"),
    ("line_number", "source line number associated with this opcode (if any), otherwise None"),
    ("label", "A label (int > 0) if this instruction is a jump target, otherwise None"),
    ("positions", "dis.Positions object holding the span of source code covered by this instruction"),
    ("cache_info", "list of (name, size, data), one for each cache entry of the instruction"),
];

/// Builds `dis` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    for name in ["sys", "types", "collections", "io"] {
        let module = import(vm, name)?;
        bind(vm, namespace, name, module)?;
    }
    // from opcode import *; from opcode import (__all__ as _opcodes_all, ...)
    let opcode = import(vm, "opcode")?;
    star(vm, namespace, opcode)?;
    for name in FROM_OPCODE {
        let value = attr(vm, opcode, name)?;
        if name == "__all__" {
            bind(vm, namespace, "_opcodes_all", value)?;
        } else {
            bind(vm, namespace, name, value)?;
        }
    }
    // from _opcode import get_executor
    let native = import(vm, "_opcode")?;
    let get_executor = attr(vm, native, "get_executor")?;
    bind(vm, namespace, "get_executor", get_executor)?;
    // __all__ = [...] + _opcodes_all; del _opcodes_all
    let all = str_list(vm, &ALL)?;
    let opcodes_all = take(vm, namespace, "_opcodes_all")?.expect("bound above");
    let all = all.value(&vm.rt);
    let all = number::binary_op(&mut vm.rt, number::BinOp::Add, all, opcodes_all)?;
    bind(vm, namespace, "__all__", all)?;
    // _have_code = (types.MethodType, types.FunctionType, types.CodeType,
    //               classmethod, staticmethod, type)
    let types = lookup(vm, namespace, "types")?.expect("bound above");
    let have_code = abi::rooted(vm, 6, |vm, held| {
        for (index, name) in ["MethodType", "FunctionType", "CodeType"].into_iter().enumerate() {
            let value = attr(vm, types, name)?;
            held.set(index, value);
        }
        for (index, name) in ["classmethod", "staticmethod", "type"].into_iter().enumerate() {
            let value = builtin(vm, name)?;
            held.set(3 + index, value);
        }
        tuple::from_slice(&mut vm.rt, held)
    })?;
    bind(vm, namespace, "_have_code", have_code)?;
    let opmap = lookup(vm, namespace, "opmap")?.expect("from opcode");
    for name in OPCODES_BEFORE {
        opcode_constant(vm, namespace, opmap, name)?;
    }
    let flags = build(vm, &FUNCTION_ATTR_FLAGS)?;
    bind(vm, namespace, "FUNCTION_ATTR_FLAGS", flags)?;
    for name in OPCODES_AFTER {
        opcode_constant(vm, namespace, opmap, name)?;
    }
    // _all_opname = list(opname); _all_opmap = dict(opmap)
    let opname = lookup(vm, namespace, "opname")?.expect("from opcode");
    let list_type = builtin(vm, "list")?;
    let all_opname = call(vm, list_type, &[opname])?;
    bind(vm, namespace, "_all_opname", all_opname)?;
    let dict_type = builtin(vm, "dict")?;
    let all_opmap = call(vm, dict_type, &[opmap])?;
    bind(vm, namespace, "_all_opmap", all_opmap)?;
    // for name, op in _specialized_opmap.items(): (the loop variables stay bound)
    //     assert op < len(_all_opname)
    //     _all_opname[op] = name
    //     _all_opmap[name] = op
    let names = Gc::<List>::exact(all_opname).expect("a new list");
    let table = Gc::<dict::Dict>::exact(all_opmap).expect("a new dict");
    let specialized = lookup(vm, namespace, "_specialized_opmap")?.expect("from opcode");
    let specialized = dict::frozen_storage(specialized).expect("a frozendict");
    let mut cursor = 0;
    while let Some((name, op)) = dict::next_item(specialized, &mut cursor) {
        bind(vm, namespace, "name", name)?;
        bind(vm, namespace, "op", op)?;
        list::setitem(&mut vm.rt, names, op, name)?;
        dict::setitem(&mut vm.rt, table, name, op)?;
    }
    // deoptmap = {specialized: base for base, family in _specializations.items()
    //             for specialized in family}
    let deoptmap = dict::new(&mut vm.rt)?;
    let deopt = Gc::<dict::Dict>::exact(deoptmap).expect("a new dict");
    let specializations = lookup(vm, namespace, "_specializations")?.expect("from opcode");
    let specializations = dict::frozen_storage(specializations).expect("a frozendict");
    let mut cursor = 0;
    while let Some((base, family)) = dict::next_item(specializations, &mut cursor) {
        let family = Gc::<tuple::Tuple>::exact(family).expect("tuples of names");
        for index in 0..tuple::len(family) {
            dict::setitem(&mut vm.rt, deopt, tuple::item(family, index), base)?;
        }
    }
    bind(vm, namespace, "deoptmap", deoptmap)?;
    let flag_names = build(vm, &COMPILER_FLAG_NAMES)?;
    bind(vm, namespace, "COMPILER_FLAG_NAMES", flag_names)?;
    // The namedtuples the members' classes derive from, named after this module as the
    // source's calls are (`namedtuple` reads its caller's module).
    let collections = lookup(vm, namespace, "collections")?.expect("bound above");
    let namedtuple = attr(vm, collections, "namedtuple")?;
    let module = module_name(vm, namespace)?;
    let name = string::from_str(&mut vm.rt, "Positions")?;
    let fields = build(vm, &POSITIONS_FIELDS)?;
    let defaults = list::from_slice(&mut vm.rt, &[Value::NONE; 4])?;
    let positions = call_kw(vm, namedtuple, &[name, fields], &[("defaults", defaults), ("module", module)])?;
    bind(vm, namespace, "Positions", positions)?;
    let name = string::from_str(&mut vm.rt, "_Instruction")?;
    let fields = build(vm, &INSTRUCTION_FIELDS)?;
    let defaults = list::from_slice(&mut vm.rt, &[Value::NONE; 3])?;
    let instruction = call_kw(vm, namedtuple, &[name, fields], &[("defaults", defaults), ("module", module)])?;
    bind(vm, namespace, "_Instruction", instruction)?;
    let doc_key = objects::intern::intern_static(&mut vm.rt, "__doc__")?;
    for (field, doc) in INSTRUCTION_DOCS {
        let descriptor = attr(vm, instruction, field)?;
        let doc = string::from_str(&mut vm.rt, doc)?;
        objects::attribute::setattr(&mut vm.rt, descriptor, doc_key, doc)?;
    }
    let name = string::from_str(&mut vm.rt, "_ExceptionTableEntryBase")?;
    let fields = string::from_str(&mut vm.rt, "start end target depth lasti")?;
    let base = call_kw(vm, namedtuple, &[name, fields], &[("module", module)])?;
    bind(vm, namespace, "_ExceptionTableEntryBase", base)?;
    for (name, value) in [("_OPNAME_WIDTH", 20), ("_OPARG_WIDTH", 5), ("_INT_BITS", 32)] {
        bind(vm, namespace, name, Value::int(value).expect("a small int"))?;
    }
    let no_lineno = string::from_str(&mut vm.rt, "  --")?;
    bind(vm, namespace, "_NO_LINENO", no_lineno)?;
    // _INT_OVERFLOW = 2 ** (_INT_BITS - 1)
    bind(vm, namespace, "_INT_OVERFLOW", Value::int(1 << 31).expect("a small int"))?;
    members::instantiate(vm, target, &members::DIS_)?;
    // UNKNOWN = _Unknown(); disco = disassemble
    let unknown = lookup(vm, namespace, "_Unknown")?.expect("a member");
    let unknown = call(vm, unknown, &[])?;
    bind(vm, namespace, "UNKNOWN", unknown)?;
    let disassemble = lookup(vm, namespace, "disassemble")?.expect("a member");
    bind(vm, namespace, "disco", disassemble)?;
    // if __name__ == "__main__": main()
    let main_name = string::from_str(&mut vm.rt, "__main__")?;
    if objects::compare::eq(&mut vm.rt, module, main_name)? {
        let main = lookup(vm, namespace, "main")?.expect("a member");
        call(vm, main, &[])?;
    }
    // The view of x2 code (ADR 0094), which the import system installs after the source runs.
    let x2 = import(vm, "_x2")?;
    let install = attr(vm, x2, "_install_dis")?;
    call(vm, install, &[target.module])?;
    Ok(())
}

/// `NAME = opmap['NAME']`.
fn opcode_constant(vm: &mut VmThread, namespace: Gc<dict::Dict>, opmap: Value, name: &'static str) -> PyResult<()> {
    let key = string::from_str(&mut vm.rt, name)?;
    let value = objects::container::getitem(&mut vm.rt, opmap, key)?;
    bind(vm, namespace, name, value)
}
