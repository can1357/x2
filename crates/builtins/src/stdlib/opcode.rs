//! CPython 3.15.2 bytecode metadata for the unchanged `opcode` and `dis` modules.
//!
//! These numbers describe CPython bytecode, never x2's register instructions. Metadata
//! comes from the CPython bytecode emitter's tables (`compiler::cpython::opcode`, generated
//! from `pycore_opcode_metadata.h` at v3.15.2) and its port of
//! `PyCompile_OpcodeStackEffectWithJump`, as in `Modules/_opcode.c`. x2 has no CPython
//! executors; requesting one reports that facility as unavailable.

use abi::Value;
use compiler::cpython::opcode::{Opcode, flag};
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

/// `IS_VALID_OPCODE`: the opcode, if `opcode` names one CPython 3.15.2 has metadata for.
fn valid_opcode(opcode: i32) -> Option<Opcode> {
    let opcode = Opcode(u16::try_from(opcode).ok()?);
    opcode.is_valid().then_some(opcode)
}

/// The `_opcode.is_valid`/`has_*` queries: whether `opcode` is valid and passes `test`.
fn query(
    rt: &mut Rt,
    args: &[Value],
    names: Value,
    function: &str,
    test: fn(Opcode) -> bool,
) -> PyResult<Value> {
    let [value] = bind(rt, function, args, names, ["opcode"], 1, 1)?;
    let opcode = c_int(rt, value)?;
    Ok(Value::from_bool(valid_opcode(opcode).is_some_and(test)))
}

fn is_valid(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    query(rt, args, names, "is_valid", |_| true)
}
fn has_arg(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    query(rt, args, names, "has_arg", |op| op.has(flag::ARG))
}
fn has_const(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    query(rt, args, names, "has_const", |op| op.has(flag::CONST))
}
fn has_name(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    query(rt, args, names, "has_name", |op| op.has(flag::NAME))
}
fn has_jump(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    query(rt, args, names, "has_jump", |op| op.has(flag::JUMP))
}
fn has_free(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    query(rt, args, names, "has_free", |op| op.has(flag::FREE))
}
fn has_local(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    query(rt, args, names, "has_local", |op| op.has(flag::LOCAL))
}
fn has_exc(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    // `IS_BLOCK_PUSH_OPCODE`.
    query(rt, args, names, "has_exc", |op| {
        matches!(
            op,
            Opcode::SETUP_FINALLY | Opcode::SETUP_WITH | Opcode::SETUP_CLEANUP
        )
    })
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
    let jump = if jump == Value::NONE {
        None
    } else if jump == Value::TRUE {
        Some(true)
    } else if jump == Value::FALSE {
        Some(false)
    } else {
        return Err(rt.raise(
            Exc::ValueError,
            "stack_effect: jump must be False, True or None",
        ));
    };
    let Some(effect) = compiler::cpython::stack_effect(opcode, argument, jump) else {
        return Err(rt.raise(Exc::ValueError, "invalid opcode or oparg"));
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
    MethodDef::method("stack_effect", NativeFn::Keywords(stack_effect)),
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
