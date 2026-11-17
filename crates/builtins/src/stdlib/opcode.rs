//! CPython 3.15.2 bytecode metadata for the unchanged `opcode` and `dis` modules.
//!
//! These numbers describe CPython bytecode, never x2's register instructions. Metadata
//! comes from CPython's `_opcode` oracle and `pycore_opcode_metadata.h` at v3.15.2.
//! x2 has no CPython executors; requesting one reports that facility as unavailable.

use abi::Value;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, int, list, number, string, tuple,
};
use vm::VmThread;

use crate::module;

/// Creates `_opcode` with CPython 3.15.2's public module surface.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let result = module::new(vm, "_opcode")?;
    let doc = string::from_str(&mut vm.rt, "Opcode support module.")?;
    module::add(vm, result, "__doc__", doc)?;
    // The flag describes the CPython metadata, not x2's execution engine.
    module::add(
        vm,
        result,
        "ENABLE_SPECIALIZATION",
        Value::int(1).expect("small integer"),
    )?;
    for method in METHODS {
        module::native(&mut vm.rt, result, method)?;
    }
    Ok(result)
}

fn keyword_tuple(names: Value) -> Option<Gc<tuple::Tuple>> {
    Gc::downcast(names)
}

// Argument Clinic checks total arity, missing required arguments, positional arity,
// and then unrecognized keywords, in that order.
fn bind<const N: usize>(
    rt: &mut Rt,
    function: &str,
    args: &[Value],
    names: Value,
    parameters: [&str; N],
    required: usize,
    max_positional: usize,
) -> PyResult<[Value; N]> {
    let keys = keyword_tuple(names);
    let count = keys.map_or(0, tuple::len);
    let positional = args.len() - count;
    if args.len() > N {
        let noun = if N == 1 { "argument" } else { "arguments" };
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}() takes at most {N} {noun} ({} given)",
                args.len()
            ),
        ));
    }
    #[expect(
        clippy::needless_range_loop,
        reason = "preserve indexed bounds checks and short-circuit evaluation order"
    )]
    for index in 0..required {
        if index >= positional
            && (parameters[index].is_empty()
                || !(0..count).any(|k| {
                    module::name_is(tuple::item(keys.expect("keywords"), k), parameters[index])
                }))
        {
            let message = if parameters[index].is_empty() {
                format!(
                    "{function}() takes at least {required} positional argument{} ({positional} given)",
                    if required == 1 { "" } else { "s" }
                )
            } else {
                format!(
                    "{function}() missing required argument '{}' (pos {})",
                    parameters[index],
                    index + 1
                )
            };
            return Err(rt.raise(Exc::TypeError, message));
        }
    }
    if positional > max_positional {
        return Err(rt.raise(Exc::TypeError, format!("{function}() takes at most {max_positional} positional arguments ({positional} given)")));
    }
    let mut result = [Value::NONE; N];
    result[..positional].copy_from_slice(&args[..positional]);
    for k in 0..count {
        let key = tuple::item(keys.expect("keywords"), k);
        let Some(index) = parameters
            .iter()
            .position(|name| !name.is_empty() && module::name_is(key, name))
        else {
            let name = Gc::<string::Str>::downcast(key).expect("keyword string");
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{function}() got an unexpected keyword argument '{}'",
                    *name
                ),
            ));
        };
        if index < positional {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument for {function}() given by name ('{}') and position ({})",
                    parameters[index],
                    index + 1
                ),
            ));
        }
        result[index] = args[positional + k];
    }
    Ok(result)
}

fn c_int(rt: &mut Rt, value: Value) -> PyResult<i32> {
    let indexed = number::index(rt, value)?;
    int::to_i64(indexed)
        .and_then(|value| i32::try_from(value).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })
}

fn query(rt: &mut Rt, args: &[Value], names: Value, function: &str, flag: u16) -> PyResult<Value> {
    let [value] = bind(rt, function, args, names, ["opcode"], 1, 1)?;
    let opcode = c_int(rt, value)?;
    let flags = usize::try_from(opcode)
        .ok()
        .and_then(|index| FLAGS.get(index))
        .copied()
        .unwrap_or(0);
    Ok(Value::from_bool(flags & flag != 0))
}

fn is_valid(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    query(rt, args, names, "is_valid", 1)
}
fn has_arg(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    query(rt, args, names, "has_arg", 2)
}
fn has_const(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    query(rt, args, names, "has_const", 4)
}
fn has_name(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    query(rt, args, names, "has_name", 8)
}
fn has_jump(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    query(rt, args, names, "has_jump", 16)
}
fn has_free(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    query(rt, args, names, "has_free", 32)
}
fn has_local(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    query(rt, args, names, "has_local", 64)
}
fn has_exc(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    query(rt, args, names, "has_exc", 128)
}

fn stack_effect(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [opcode, argument, jump] = bind(rt, "stack_effect", args, names, ["", "", "jump"], 1, 2)?;
    let opcode = c_int(rt, opcode)?;
    // CPython converts oparg with PyLong_AsLong and then casts to C int, unlike
    // opcode's range-checked conversion. Preserve the low 32 bits after the cast.
    let argument = if argument.is_none() {
        0
    } else {
        let indexed = number::index(rt, argument)?;
        int::to_i64(indexed).ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C long",
            )
        })? as i32
    };
    if jump != Value::NONE && jump != Value::TRUE && jump != Value::FALSE {
        return Err(rt.raise(
            Exc::ValueError,
            "stack_effect: jump must be False, True or None",
        ));
    }
    let Some((popped, pushed)) = stack_counts(opcode, argument) else {
        return Err(rt.raise(Exc::ValueError, "invalid opcode or oparg"));
    };
    if popped < 0 || pushed < 0 {
        return Err(rt.raise(Exc::ValueError, "invalid opcode or oparg"));
    }
    let effect = if (263..=265).contains(&opcode) && jump == Value::FALSE {
        0
    } else {
        pushed - popped
    };
    int::from_i64(rt, i64::from(effect))
}

fn strings(rt: &mut Rt, values: &[&str]) -> PyResult<Value> {
    let ty = rt.ty(BuiltinType::List);
    let result = list::new_empty(rt, ty)?;
    for value in values {
        let value = string::from_str(rt, value)?;
        list::append(rt, result, value)?;
    }
    Ok(result.value(rt))
}

fn get_intrinsic1_descs(rt: &mut Rt, _: Value) -> PyResult<Value> {
    strings(rt, INTRINSIC1)
}
fn get_intrinsic2_descs(rt: &mut Rt, _: Value) -> PyResult<Value> {
    strings(rt, INTRINSIC2)
}
fn get_special_method_names(rt: &mut Rt, _: Value) -> PyResult<Value> {
    strings(rt, SPECIAL_METHODS)
}
fn get_nb_ops(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let ty = rt.ty(BuiltinType::List);
    let result = list::new_empty(rt, ty)?;
    for &(name, symbol) in NB_OPS {
        let name = string::from_str(rt, name)?;
        let symbol = string::from_str(rt, symbol)?;
        let pair = tuple::from_slice(rt, &[name, symbol])?;
        list::append(rt, result, pair)?;
    }
    Ok(result.value(rt))
}
const fn get_specialization_stats(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(Value::NONE)
}

fn get_executor(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [code, offset] = bind(rt, "get_executor", args, names, ["code", "offset"], 2, 2)?;
    c_int(rt, offset)?;
    if !rt.is_exact(code, BuiltinType::Code) {
        let name = rt.type_name(code).to_string();
        let mut end = name.len().min(100);
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        return Err(rt.raise(
            Exc::TypeError,
            format!("expected a code object, not '{}'", &name[..end]),
        ));
    }
    Err(rt.raise(
        Exc::RuntimeError,
        "Executors are not available in this build",
    ))
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("stack_effect", NativeFn::Keywords(stack_effect))
        .with_doc("Compute the stack effect of the opcode."),
    MethodDef::method("is_valid", NativeFn::Keywords(is_valid)),
    MethodDef::method("has_arg", NativeFn::Keywords(has_arg)),
    MethodDef::method("has_const", NativeFn::Keywords(has_const)),
    MethodDef::method("has_name", NativeFn::Keywords(has_name)),
    MethodDef::method("has_jump", NativeFn::Keywords(has_jump)),
    MethodDef::method("has_free", NativeFn::Keywords(has_free)),
    MethodDef::method("has_local", NativeFn::Keywords(has_local)),
    MethodDef::method("has_exc", NativeFn::Keywords(has_exc)),
    MethodDef::method(
        "get_intrinsic1_descs",
        NativeFn::NoArgs(get_intrinsic1_descs),
    ),
    MethodDef::method(
        "get_intrinsic2_descs",
        NativeFn::NoArgs(get_intrinsic2_descs),
    ),
    MethodDef::method(
        "get_special_method_names",
        NativeFn::NoArgs(get_special_method_names),
    ),
    MethodDef::method("get_nb_ops", NativeFn::NoArgs(get_nb_ops)),
    MethodDef::method(
        "get_specialization_stats",
        NativeFn::NoArgs(get_specialization_stats),
    ),
    MethodDef::method("get_executor", NativeFn::Keywords(get_executor)),
];

// Generated from the CPython 3.15.2 oracle; bits are valid/arg/const/name/jump/free/local/exc.
const FLAGS: [u16; 267] = [
    1, 1, 1, 65, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 11, 35, 67,
    11, 11, 3, 3, 19, 3, 19, 3, 3, 11, 11, 3, 19, 19, 19, 3, 3, 11, 3, 7, 67, 67, 67, 67, 67, 67,
    67, 35, 11, 11, 11, 3, 3, 11, 35, 3, 3, 19, 19, 19, 19, 3, 3, 19, 3, 3, 3, 11, 35, 67, 67, 67,
    11, 11, 3, 3, 3, 3, 0, 0, 0, 0, 0, 0, 0, 0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 3,
    3, 3, 3, 3, 3, 3, 1, 3, 1, 3, 3, 3, 1, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 19,
    19, 19, 19, 1, 1, 19, 19, 3, 3, 11, 3, 3, 3, 3, 3, 3, 3, 3, 3, 11, 3, 3, 11, 11, 1, 3, 19, 3,
    19, 1, 1, 11, 1, 1, 1, 1, 1, 1, 1, 1, 3, 3, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1,
    1, 19, 1, 3, 1, 3, 3, 3, 3, 3, 1, 3, 19, 11, 3, 3, 1, 3, 1, 3, 3, 1, 19, 19, 19, 19, 67, 1,
    131, 131, 131, 67,
];

// Generated from CPython 3.15.2's pycore_opcode_metadata.h (`_PyOpcode_num_popped` and
// `_PyOpcode_num_pushed`); Python/flowgraph.c rejects specialized instructions and
// negative stack counts before subtraction, and SETUP_* jump handling lives in
// stack_effect above. Counts are computed in 64 bits and truncated like C `int`.
const fn stack_counts(opcode: i32, argument: i32) -> Option<(i32, i32)> {
    let a = argument as i64;
    Some(match opcode {
        0 | 17 | 25 | 26 | 34 | 58 | 60 | 61 | 62 | 63 | 67 | 74 | 75 | 76 | 96 | 128 | 237
        | 238 | 239 | 244 | 252 | 253 | 254 | 255 | 256 | 257 | 260 | 262 => (0, 0),
        1 | 10 | 98 | 235 => (3, 1),
        2 | 13 | 42 | 52 | 54 | 55 | 72 | 73 | 107 => (2, 1),
        4 | 251 => (4, 1),
        5 | 6 => (2, 2),
        7 => (4, 3),
        8 | 28 | 66 | 109 | 113 | 234 | 247 => (2, 0),
        9 | 11 | 18 | 27 | 29 | 59 | 99 | 100 | 101 | 102 | 110 | 111 | 114 | 115 | 240 | 241
        | 242 | 243 | 266 => (1, 0),
        12 | 14 | 21 | 33 | 37 | 38 | 39 | 40 | 51 | 56 | 69 | 89 | 90 | 112 | 119 | 245 | 246
        | 258 | 259 => (1, 1),
        15 | 16 | 23 | 24 | 30 | 70 | 71 | 94 => (1, 2),
        19 | 20 | 31 | 32 | 80 | 81 | 82 | 83 | 84 | 85 | 87 | 92 | 93 | 261 | 264 | 265 => (0, 1),
        22 | 68 | 236 => (2, 3),
        35 => (4, 0),
        36 => (3, 0),
        41 => (5, 6),
        43 => ((2 + (a & 1)) as i32, 1),
        44 | 46 | 47 | 48 | 49 => (argument, 1),
        45 => ((a * 2) as i32, 1),
        50 | 249 => ((2 + a) as i32, 1),
        53 | 250 => ((3 + a) as i32, 1),
        57 => ((1 + (a - 1)) as i32, (2 + (a - 1)) as i32),
        64 => ((5 + (a - 1)) as i32, (4 + (a - 1)) as i32),
        65 | 77 | 78 | 106 | 108 => ((2 + (a - 1)) as i32, (1 + (a - 1)) as i32),
        79 => (1, (1 + (a & 1)) as i32),
        86 | 88 | 263 => (0, 2),
        91 => (0, (1 + (a & 1)) as i32),
        95 | 248 => (3, (1 + (a & 1)) as i32),
        97 => ((3 + (a - 1)) as i32, (1 + (a - 1)) as i32),
        103 => (argument, 0),
        104 => ((1 + a) as i32, argument),
        105 => (3, 3),
        116 => ((2 + (a - 2)) as i32, (2 + (a - 2)) as i32),
        117 => (1, (1 + (a & 0xff) + (a >> 8)) as i32),
        118 => (1, argument),
        233 => (3, 2),
        _ => return None,
    })
}

const INTRINSIC1: &[&str] = &[
    "INTRINSIC_1_INVALID",
    "INTRINSIC_PRINT",
    "INTRINSIC_IMPORT_STAR",
    "INTRINSIC_STOPITERATION_ERROR",
    "INTRINSIC_ASYNC_GEN_WRAP",
    "INTRINSIC_UNARY_POSITIVE",
    "INTRINSIC_LIST_TO_TUPLE",
    "INTRINSIC_TYPEVAR",
    "INTRINSIC_PARAMSPEC",
    "INTRINSIC_TYPEVARTUPLE",
    "INTRINSIC_SUBSCRIPT_GENERIC",
    "INTRINSIC_TYPEALIAS",
];

const INTRINSIC2: &[&str] = &[
    "INTRINSIC_2_INVALID",
    "INTRINSIC_PREP_RERAISE_STAR",
    "INTRINSIC_TYPEVAR_WITH_BOUND",
    "INTRINSIC_TYPEVAR_WITH_CONSTRAINTS",
    "INTRINSIC_SET_FUNCTION_TYPE_PARAMS",
    "INTRINSIC_SET_TYPEPARAM_DEFAULT",
];

const SPECIAL_METHODS: &[&str] = &["__enter__", "__exit__", "__aenter__", "__aexit__"];

const NB_OPS: &[(&str, &str)] = &[
    ("NB_ADD", "+"),
    ("NB_AND", "&"),
    ("NB_FLOOR_DIVIDE", "//"),
    ("NB_LSHIFT", "<<"),
    ("NB_MATRIX_MULTIPLY", "@"),
    ("NB_MULTIPLY", "*"),
    ("NB_REMAINDER", "%"),
    ("NB_OR", "|"),
    ("NB_POWER", "**"),
    ("NB_RSHIFT", ">>"),
    ("NB_SUBTRACT", "-"),
    ("NB_TRUE_DIVIDE", "/"),
    ("NB_XOR", "^"),
    ("NB_INPLACE_ADD", "+="),
    ("NB_INPLACE_AND", "&="),
    ("NB_INPLACE_FLOOR_DIVIDE", "//="),
    ("NB_INPLACE_LSHIFT", "<<="),
    ("NB_INPLACE_MATRIX_MULTIPLY", "@="),
    ("NB_INPLACE_MULTIPLY", "*="),
    ("NB_INPLACE_REMAINDER", "%="),
    ("NB_INPLACE_OR", "|="),
    ("NB_INPLACE_POWER", "**="),
    ("NB_INPLACE_RSHIFT", ">>="),
    ("NB_INPLACE_SUBTRACT", "-="),
    ("NB_INPLACE_TRUE_DIVIDE", "/="),
    ("NB_INPLACE_XOR", "^="),
    ("NB_SUBSCR", "[]"),
];
