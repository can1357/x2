//! CPython's architecture-independent marshal formats, versions 0 through 6.
//!
//! Version 3+ output registers every non-singleton value, rather than consulting
//! CPython's reference counts (which a tracing-GC runtime does not have). This is
//! valid CPython-readable data and retains sharing and cycles.
//!
//! Code objects hold x2 bytecode, so they use a type code CPython does not know (ADR 0079):
//! [`CODE`], then [`CODE_UNIT`] and the `i32` length and bytes of the code's unit as
//! `compiler::cache` encodes it (its own magic rejects another build's opcodes; loading
//! verifies it); [`CODE_STAND_IN`] and a tuple of `types.CodeType` fields; or [`CODE_TWIN`]
//! and those fields followed by the twin's original code object. CPython's own code
//! objects (`c`) are refused.

mod reader;
mod writer;

use abi::Value;
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, attribute, bytes, call, descr, int, intern, number,
    string, tuple,
};
use vm::VmThread;

const VERSION: i32 = 6;
const MAX_DEPTH: usize = 2000;
const FLAG_REF: u8 = 0x80;
/// x2's code-object type code (unknown to CPython, whose code objects are `c`).
const CODE: u8 = b'C';
/// [`CODE`] payload: a `compiler::cache` blob.
const CODE_UNIT: u8 = 0;
/// [`CODE`] payload: the `types.CodeType` fields of a stand-in code object.
const CODE_STAND_IN: u8 = 1;
/// [`CODE`] payload: a twin's `types.CodeType` fields followed by its original code object.
const CODE_TWIN: u8 = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodePermission {
    Allow,
    Disallow,
}

#[derive(Clone, Copy)]
struct Options {
    version: i32,
    code: CodePermission,
}

/// Creates the native `marshal` module and its four serialization functions.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let name = intern::intern_static(&mut vm.rt, "marshal")?;
    let module = vm::module::new(&mut vm.rt, name)?;
    let module = module.value(&vm.rt);
    for definition in METHODS {
        let function = descr::new_native_function(&mut vm.rt, definition, module)?;
        crate::module::add(vm, module, definition.name, function)?;
    }
    crate::module::add(
        vm,
        module,
        "version",
        Value::int(i64::from(VERSION)).expect("version"),
    )?;
    let doc = string::from_str(&mut vm.rt, MODULE_DOC)?;
    crate::module::add(vm, module, "__doc__", doc)?;
    Ok(module)
}

fn arguments(
    rt: &mut Rt,
    name: &str,
    args: &[Value],
    names: Value,
    minimum: usize,
    maximum: usize,
) -> PyResult<(usize, Option<Value>)> {
    let names = Gc::<tuple::Tuple>::downcast(names);
    let keywords = names.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if args.len() > maximum + 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes at most {} arguments ({} given)",
                maximum + 1,
                args.len()
            ),
        ));
    }
    if positional < minimum || positional > maximum {
        let (qualifier, limit) = if minimum == maximum {
            ("exactly", minimum)
        } else if positional < minimum {
            ("at least", minimum)
        } else {
            ("at most", maximum)
        };
        let plural = if limit == 1 { "argument" } else { "arguments" };
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}() takes {qualifier} {limit} positional {plural} ({positional} given)"),
        ));
    }
    let mut code = None;
    if let Some(names) = names {
        for index in 0..keywords {
            let key = tuple::item(names, index);
            if !crate::module::name_is(key, "allow_code") {
                let key = Gc::<string::Str>::downcast(key).expect("keyword string");
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("{name}() got an unexpected keyword argument '{}'", *key),
                ));
            }
            code = Some(args[positional + index]);
        }
    }
    Ok((positional, code))
}

fn permission(rt: &mut Rt, code: Option<Value>) -> PyResult<CodePermission> {
    match code {
        Some(value) if !number::truthy(rt, value)? => Ok(CodePermission::Disallow),
        _ => Ok(CodePermission::Allow),
    }
}

fn options(rt: &mut Rt, version: Option<Value>, code: Option<Value>) -> PyResult<Options> {
    let version = match version {
        Some(value) => {
            let value = number::index(rt, value)?;
            int::to_i64(value)
                .and_then(|value| i32::try_from(value).ok())
                .ok_or_else(|| {
                    rt.raise(
                        Exc::OverflowError,
                        "Python int too large to convert to C int",
                    )
                })?
        }
        None => VERSION,
    };
    Ok(Options {
        version,
        code: permission(rt, code)?,
    })
}

fn dumps(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let (positional, code) = arguments(rt, "dumps", args, names, 1, 2)?;
    let options = options(rt, args.get(1).copied().filter(|_| positional == 2), code)?;
    let data = writer::encode(rt, args[0], options)?;
    bytes::from_bytes(rt, &data)
}

fn dump(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let (positional, code) = arguments(rt, "dump", args, names, 2, 3)?;
    let options = options(rt, args.get(2).copied().filter(|_| positional == 3), code)?;
    let data = writer::encode(rt, args[0], options)?;
    let data = bytes::from_bytes(rt, &data)?;
    named_call(rt, args[1], "write", &[data])
}

fn loads(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let (_, code) = arguments(rt, "loads", args, names, 1, 1)?;
    // The clinic buffer conversion precedes allow_code.__bool__.
    let source = reader::Source::from_value(rt, args[0])?;
    let export = source.export();
    let result = (|| {
        let code = permission(rt, code)?;
        reader::decode(rt, source, code)
    })();
    reader::release_input(rt, export, result)
}

fn load(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let (_, code) = arguments(rt, "load", args, names, 1, 1)?;
    let code = permission(rt, code)?;
    let empty = named_call(rt, args[0], "read", &[Value::int(0).expect("zero")])?;
    if !rt.has_type_flags(empty, objects::TypeFlags::BYTES_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            format!("file.read() returned not bytes but {}", rt.type_name(empty)),
        ));
    }
    reader::decode(rt, reader::Source::File(args[0]), code)
}

fn named_call(rt: &mut Rt, object: Value, name: &'static str, args: &[Value]) -> PyResult<Value> {
    let name = intern::intern_static(rt, name)?;
    let callable = attribute::getattr(rt, object, name)?;
    call::call(rt, callable, args, Value::NONE)
}

fn bad_data(rt: &mut Rt, reason: &str) -> objects::Raised {
    rt.raise(Exc::ValueError, format!("bad marshal data ({reason})"))
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("dumps", NativeFn::Keywords(dumps)),
    MethodDef::method("loads", NativeFn::Keywords(loads)),
    MethodDef::method("dump", NativeFn::Keywords(dump)),
    MethodDef::method("load", NativeFn::Keywords(load)),
];

const MODULE_DOC: &str = "This module contains functions that can read and write Python values in\na binary format. The format is specific to Python, but independent of\nmachine architecture issues.\n\nNot all Python object types are supported; in general, only objects\nwhose value is independent from a particular invocation of Python can be\nwritten and read by this module. The following types are supported:\nNone, integers, floating-point numbers, strings, bytes, bytearrays,\ntuples, lists, sets, dictionaries, and code objects, where it\nshould be understood that tuples, lists and dictionaries are only\nsupported as long as the values contained therein are themselves\nsupported; and recursive lists and dictionaries should not be written\n(they will cause infinite loops).\n\nVariables:\n\nversion -- indicates the format that the module uses. Version 0 is the\n    historical format, version 1 shares interned strings and version 2\n    uses a binary format for floating-point numbers.\n    Version 3 shares common object references (New in version 3.4).\n\nFunctions:\n\ndump() -- write value to a file\nload() -- read value from a file\ndumps() -- marshal value as a bytes object\nloads() -- read value from a bytes-like object";
