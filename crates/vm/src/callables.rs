//! Python-visible function, code and closure-cell attributes.

use abi::{Ins, Op, Role, SiteKind, Value, Wide};
use compiler::{CellSource, Location};
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, Name, NativeFn, PyResult, RichOp, Rt, Slot, compare, descr,
    int,
};

use crate::call;
use crate::cell::{self, ClosureCell};
use crate::code::Code;
use crate::function::{self, Function, FunctionField};
use crate::module::{self, Module};
use crate::scratch::rooted;
use crate::state::VmThread;

/// Installs the attributes of the interpreter's function, code and cell families.
pub fn install(vm: &mut VmThread) -> PyResult<()> {
    vm.install_methods(BuiltinType::Function, FUNCTION_METHODS)?;
    vm.install_methods(BuiltinType::Code, CODE_METHODS)?;
    vm.install_methods(BuiltinType::Cell, CELL_METHODS)
}

fn function(this: Value) -> Gc<Function> {
    Gc::<Function>::exact(this).expect("function descriptor receiver")
}

fn code(this: Value) -> Gc<Code> {
    Gc::<Code>::downcast(this).expect("code descriptor receiver")
}

fn closure_cell(this: Value) -> Gc<ClosureCell> {
    Gc::<ClosureCell>::downcast(this).expect("cell descriptor receiver")
}

fn readonly(rt: &mut Rt, _this: Value, _value: Option<Value>) -> PyResult<()> {
    Err(rt.raise(Exc::AttributeError, "readonly attribute"))
}

fn field_get<const FIELD: usize>(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(function(this).field(FIELDS[FIELD]))
}

const FIELDS: [FunctionField; 12] = [
    FunctionField::Globals,
    FunctionField::Builtins,
    FunctionField::Defaults,
    FunctionField::KwDefaults,
    FunctionField::Closure,
    FunctionField::Name,
    FunctionField::QualName,
    FunctionField::Doc,
    FunctionField::Module,
    FunctionField::Annotate,
    FunctionField::Annotations,
    FunctionField::TypeParams,
];

fn field_set<const FIELD: usize>(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let field = FIELDS[FIELD];
    let value = value.unwrap_or(Value::NONE);
    let error = match field {
        FunctionField::Defaults if !value.is_none() && Gc::<Tuple>::downcast(value).is_none() => {
            Some("__defaults__ must be set to a tuple object")
        }
        FunctionField::KwDefaults if !value.is_none() && Gc::<Dict>::downcast(value).is_none() => {
            Some("__kwdefaults__ must be set to a dict object")
        }
        FunctionField::Name if Gc::<Str>::downcast(value).is_none() => {
            Some("__name__ must be set to a string object")
        }
        FunctionField::QualName if Gc::<Str>::downcast(value).is_none() => {
            Some("__qualname__ must be set to a string object")
        }
        FunctionField::TypeParams if Gc::<Tuple>::downcast(value).is_none() => {
            Some("__type_params__ must be set to a tuple")
        }
        _ => None,
    };
    if let Some(error) = error {
        return Err(rt.raise(Exc::TypeError, error));
    }
    // SAFETY: these methods are installed only on a VM-owned runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    function::set_field(vm, function(this), field, value);
    Ok(())
}

fn get_code(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(function(this).code().value(rt))
}

fn free_count(code: Gc<Code>) -> usize {
    code.cells()
        .iter()
        .filter(|cell| matches!(cell.source, CellSource::Closure(_)))
        .count()
}

fn set_code(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(code) = value.and_then(Gc::<Code>::downcast) else {
        return Err(rt.raise(Exc::TypeError, "__code__ must be set to a code object"));
    };
    let function = function(this);
    let needed = Gc::<Tuple>::downcast(function.closure()).map_or(0, tuple::len);
    let actual = free_count(code);
    if needed != actual {
        let name = Gc::<Str>::downcast(function.field(FunctionField::Name)).expect("function name");
        return Err(rt.raise(
            Exc::ValueError,
            format_args!(
                "{}() requires a code object with {needed} free vars, not {actual}",
                *name
            ),
        ));
    }
    // SAFETY: native methods execute on the VM's runtime.
    function::set_code(unsafe { VmThread::from_rt(rt) }, function, code);
    Ok(())
}

fn get_annotations(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let function = function(this);
    let cached = function.field(FunctionField::Annotations);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let annotate = function.field(FunctionField::Annotate);
    let annotations = if annotate.is_none() {
        dict::new(rt)?
    } else {
        let annotations = objects::call::call(
            rt,
            annotate,
            &[Value::int(1).expect("format VALUE")],
            Value::NONE,
        )?;
        if Gc::<Dict>::downcast(annotations).is_none() {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "__annotate__ returned non-dict of type '{}'",
                    rt.type_name(annotations)
                ),
            ));
        }
        annotations
    };
    // SAFETY: native methods execute on the VM's runtime.
    function::set_field(
        unsafe { VmThread::from_rt(rt) },
        function,
        FunctionField::Annotations,
        annotations,
    );
    Ok(annotations)
}

fn set_annotations(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let value = value.unwrap_or(Value::NONE);
    if !value.is_none() && Gc::<Dict>::downcast(value).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            "__annotations__ must be set to a dict object",
        ));
    }
    // SAFETY: native methods execute on the VM's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let function = function(this);
    function::set_field(
        vm,
        function,
        FunctionField::Annotations,
        if value.is_none() {
            Value::UNBOUND
        } else {
            value
        },
    );
    function::set_field(vm, function, FunctionField::Annotate, Value::NONE);
    Ok(())
}

fn set_annotate(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "__annotate__ cannot be deleted"));
    };
    if !value.is_none() && rt.type_of(value).slot(Slot::Call).is_none() {
        return Err(rt.raise(Exc::TypeError, "__annotate__ must be callable or None"));
    }
    // SAFETY: native methods execute on the VM's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let function = function(this);
    function::set_field(vm, function, FunctionField::Annotate, value);
    if !value.is_none() {
        function::set_field(vm, function, FunctionField::Annotations, Value::UNBOUND);
    }
    Ok(())
}

fn function_get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let instance = args[0];
    if instance.is_none() {
        if args.get(1).is_none_or(|owner| owner.is_none()) {
            return Err(rt.raise(Exc::TypeError, "__get__(None, None) is invalid"));
        }
        return Ok(this);
    }
    descr::new_bound_method(rt, this, instance)
}

fn function_call(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    // SAFETY: native methods execute on the VM's runtime.
    call::call_python(unsafe { VmThread::from_rt(rt) }, this, args, kwnames)
}

fn surrounded(rt: &mut Rt, prefix: &str, text: Value, suffix: &str) -> PyResult<Value> {
    let text = Gc::<Str>::downcast(text).expect("string field");
    let points: Vec<u32> = prefix
        .chars()
        .map(u32::from)
        .chain(string::code_points(text))
        .chain(suffix.chars().map(u32::from))
        .collect();
    string::from_code_points(rt, &points)
}

fn function_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    surrounded(
        rt,
        "<function ",
        function(this).field(FunctionField::QualName),
        &format!(" at 0x{:x}>", this.id()),
    )
}

fn function_new(rt: &mut Rt, _this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    const NAMES: [&str; 6] = [
        "code",
        "globals",
        "name",
        "argdefs",
        "closure",
        "kwdefaults",
    ];
    let names = Gc::<Tuple>::exact(kwnames);
    let nkw = names.map_or(0, tuple::len);
    let npos = args.len() - nkw;
    if npos > NAMES.len() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "function() takes at most 6 arguments ({} given)",
                args.len()
            ),
        ));
    }
    rooted(rt, NAMES.len(), |rt, values| {
        let mut present = [false; 6];
        values[..npos].copy_from_slice(&args[..npos]);
        present[..npos].fill(true);
        for i in 0..nkw {
            let name = tuple::item(names.expect("keyword names"), i);
            let Some(text) = Gc::<Str>::downcast(name) else {
                return Err(rt.raise(Exc::TypeError, "function() keywords must be strings"));
            };
            let text = text.to_string();
            let Some(index) = NAMES.iter().position(|&name| name == text) else {
                let suggestion = call::suggestion(&text, &NAMES)
                    .map_or_else(String::new, |name| format!(". Did you mean '{name}'?"));
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "function() got an unexpected keyword argument '{text}'{suggestion}"
                    ),
                ));
            };
            if present[index] {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "argument for function() given by name ('{}') and position ({})",
                        NAMES[index],
                        index + 1
                    ),
                ));
            }
            values[index] = args[npos + i];
            present[index] = true;
        }
        for index in 0..2 {
            if !present[index] {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "function() missing required argument '{}' (pos {})",
                        NAMES[index],
                        index + 1
                    ),
                ));
            }
        }
        let Some(code) = Gc::<Code>::downcast(values[0]) else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "function() argument 'code' must be code, not {}",
                    rt.type_name(values[0])
                ),
            ));
        };
        let Some(globals) = Gc::<Dict>::downcast(values[1]) else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "function() argument 'globals' must be dict, not {}",
                    rt.type_name(values[1])
                ),
            ));
        };
        for (valid, message) in [
            (
                values[2].is_none() || Gc::<Str>::downcast(values[2]).is_some(),
                "arg 3 (name) must be None or string",
            ),
            (
                values[3].is_none() || Gc::<Tuple>::downcast(values[3]).is_some(),
                "arg 4 (defaults) must be None or tuple",
            ),
            (
                values[4].is_none() || Gc::<Tuple>::downcast(values[4]).is_some(),
                "arg 5 (closure) must be None or tuple",
            ),
            (
                values[5].is_none() || Gc::<Dict>::downcast(values[5]).is_some(),
                "arg 6 (kwdefaults) must be None or dict",
            ),
        ] {
            if !valid {
                return Err(rt.raise(Exc::TypeError, message));
            }
        }
        let count = free_count(code);
        let closure = Gc::<Tuple>::downcast(values[4]);
        if count != 0 && closure.is_none() {
            return Err(rt.raise(Exc::TypeError, "arg 5 (closure) must be tuple"));
        }
        if let Some(closure) = closure {
            let actual = tuple::len(closure);
            if count != actual {
                let name = Gc::<Str>::downcast(code.name()).expect("code name");
                return Err(rt.raise(
                    Exc::ValueError,
                    format_args!("{} requires closure of length {count}, not {actual}", *name),
                ));
            }
            for index in 0..actual {
                let cell = tuple::item(closure, index);
                if Gc::<ClosureCell>::downcast(cell).is_none() {
                    return Err(rt.raise(
                        Exc::TypeError,
                        format_args!(
                            "arg 5 (closure) expected cell, found {}",
                            rt.type_name(cell)
                        ),
                    ));
                }
            }
        }
        let key = rt.name(Name::Builtins);
        let builtins = dict::lookup(rt, globals, key)?;
        // SAFETY: native methods execute on the VM's runtime.
        let vm = unsafe { VmThread::from_rt(rt) };
        let builtins = if let Some(value) = builtins {
            Gc::<Module>::downcast(value)
                .map_or(value, |module| module::namespace(module).value(&vm.rt))
        } else {
            // SAFETY: the published caller (including the sentinel) has a header.
            let caller = unsafe { crate::frame::header(vm.rt.th.base, abi::FUNC_SLOT) };
            Gc::<Function>::exact(caller).map_or_else(|| vm.builtins(), |caller| caller.builtins())
        };
        let function = function::new(vm, code, values[1], builtins)?;
        for (index, field) in [
            (2, FunctionField::Name),
            (3, FunctionField::Defaults),
            (4, FunctionField::Closure),
            (5, FunctionField::KwDefaults),
        ] {
            if !values[index].is_none() {
                function::set_field(vm, function, field, values[index]);
            }
        }
        Ok(function.value(&vm.rt))
    })
}

static FUNCTION_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(function_new)),
    MethodDef::getset("__code__", get_code, set_code),
    MethodDef::getset("__globals__", field_get::<0>, readonly),
    MethodDef::getset("__builtins__", field_get::<1>, readonly),
    MethodDef::getset("__defaults__", field_get::<2>, field_set::<2>),
    MethodDef::getset("__kwdefaults__", field_get::<3>, field_set::<3>),
    MethodDef::getset("__closure__", field_get::<4>, readonly),
    MethodDef::getset("__name__", field_get::<5>, field_set::<5>),
    MethodDef::getset("__qualname__", field_get::<6>, field_set::<6>),
    MethodDef::getset("__doc__", field_get::<7>, field_set::<7>),
    MethodDef::getset("__module__", field_get::<8>, field_set::<8>),
    MethodDef::getset("__annotate__", field_get::<9>, set_annotate),
    MethodDef::getset("__annotations__", get_annotations, set_annotations),
    MethodDef::getset("__type_params__", field_get::<11>, field_set::<11>),
    objects::typeops::SUBTYPE_DICT,
    MethodDef::method(
        "__get__",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: function_get,
        },
    ),
    MethodDef::method("__call__", NativeFn::Keywords(function_call)),
    MethodDef::method("__repr__", NativeFn::NoArgs(function_repr)),
];

fn cell_new(rt: &mut Rt, _this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    if !kwnames.is_none() && tuple::len(Gc::<Tuple>::exact(kwnames).expect("keyword names")) != 0 {
        return Err(rt.raise(Exc::TypeError, "cell() takes no keyword arguments"));
    }
    if args.len() > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("cell expected at most 1 argument, got {}", args.len()),
        ));
    }
    let cell = cell::new(rt, args.first().copied().unwrap_or(Value::UNBOUND))?;
    Ok(cell.value(rt))
}

fn cell_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = closure_cell(this).get();
    if value.is_unbound() {
        Err(rt.raise(Exc::ValueError, "Cell is empty"))
    } else {
        Ok(value)
    }
}

fn cell_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    cell::set(rt, closure_cell(this), value.unwrap_or(Value::UNBOUND));
    Ok(())
}

fn cell_compare(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    let Some(other) = Gc::<ClosureCell>::downcast(other) else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    let left = closure_cell(this).get();
    let right = other.get();
    if left.is_unbound() || right.is_unbound() {
        return Ok(Value::from_bool(
            op.holds((!left.is_unbound()).cmp(&(!right.is_unbound()))),
        ));
    }
    compare::rich_compare(rt, left, right, op)
}

macro_rules! cell_comparisons {
    ($(($function:ident, $op:ident)),* $(,)?) => { $(
        fn $function(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
            cell_compare(rt, this, other, RichOp::$op)
        }
    )* };
}
cell_comparisons!(
    (cell_lt, Lt),
    (cell_le, Le),
    (cell_eq, Eq),
    (cell_ne, Ne),
    (cell_gt, Gt),
    (cell_ge, Ge)
);

fn cell_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let cell = closure_cell(this);
    let value = cell.get();
    let text = if value.is_unbound() {
        format!("<cell at 0x{:x}: empty>", this.id())
    } else {
        format!(
            "<cell at 0x{:x}: {} object at 0x{:x}>",
            this.id(),
            rt.type_name(value),
            value.id()
        )
    };
    string::from_str(rt, &text)
}

static CELL_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(cell_new)),
    MethodDef::getset("cell_contents", cell_get, cell_set),
    MethodDef::method("__repr__", NativeFn::NoArgs(cell_repr)),
    MethodDef::method("__lt__", NativeFn::OneArg(cell_lt)),
    MethodDef::method("__le__", NativeFn::OneArg(cell_le)),
    MethodDef::method("__eq__", NativeFn::OneArg(cell_eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(cell_ne)),
    MethodDef::method("__gt__", NativeFn::OneArg(cell_gt)),
    MethodDef::method("__ge__", NativeFn::OneArg(cell_ge)),
    MethodDef::none("__hash__"),
];

macro_rules! code_value_getters {
    ($(($getter:ident, $accessor:ident)),* $(,)?) => { $(
        fn $getter(_rt: &mut Rt, this: Value) -> PyResult<Value> { Ok(code(this).$accessor()) }
    )* };
}
code_value_getters!(
    (co_name, name),
    (co_qualname, qualname),
    (co_filename, filename)
);

macro_rules! code_int_getters {
    ($(($getter:ident, $accessor:ident)),* $(,)?) => { $(
        fn $getter(rt: &mut Rt, this: Value) -> PyResult<Value> { int::from_i64(rt, code(this).$accessor() as i64) }
    )* };
}
code_int_getters!(
    (co_firstlineno, first_line),
    (co_flags, flags),
    (co_argcount, argcount),
    (co_posonlyargcount, posonly),
    (co_kwonlyargcount, kwonly),
    (co_stacksize, framesize)
);

fn local_slots(code: Gc<Code>) -> impl Iterator<Item = usize> {
    (code.param_base()..code.nlocals()).filter(move |&slot| {
        slot < code.clear_start()
            || !code
                .cells()
                .iter()
                .any(|cell| cell.source == CellSource::Slot(slot as u32))
    })
}

fn co_nlocals(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(rt, local_slots(code(this)).count() as i64)
}

fn co_varnames(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = code(this);
    rooted(rt, local_slots(code).count(), |rt, slots| {
        for (output, index) in slots.iter_mut().zip(local_slots(code)) {
            *output = code.slot_name(index);
        }
        tuple::from_slice(rt, slots)
    })
}

fn co_cellvars(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = code(this);
    let mut indices: Vec<usize> = code
        .cells()
        .iter()
        .enumerate()
        .filter_map(|(index, cell)| matches!(cell.source, CellSource::Slot(_)).then_some(index))
        .collect();
    indices.sort_by(|&a, &b| {
        let param_slot = |index: usize| match code.cells()[index].source {
            CellSource::Slot(slot) if (slot as usize) < code.clear_start() => Some(slot),
            _ => None,
        };
        match (param_slot(a), param_slot(b)) {
            (Some(a), Some(b)) => a.cmp(&b),
            (Some(_), None) => core::cmp::Ordering::Less,
            (None, Some(_)) => core::cmp::Ordering::Greater,
            (None, None) => string::compare(
                Gc::<Str>::downcast(code.name_at(code.cells()[a].name)).expect("cell name"),
                Gc::<Str>::downcast(code.name_at(code.cells()[b].name)).expect("cell name"),
            ),
        }
    });
    cell_names(rt, code, &indices)
}

fn co_freevars(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = code(this);
    let mut indices: Vec<usize> = code
        .cells()
        .iter()
        .enumerate()
        .filter_map(|(index, cell)| matches!(cell.source, CellSource::Closure(_)).then_some(index))
        .collect();
    indices.sort_by_key(|&index| match code.cells()[index].source {
        CellSource::Closure(index) => index,
        CellSource::Slot(_) => unreachable!(),
    });
    cell_names(rt, code, &indices)
}

fn cell_names(rt: &mut Rt, code: Gc<Code>, indices: &[usize]) -> PyResult<Value> {
    rooted(rt, indices.len(), |rt, slots| {
        for (slot, &index) in slots.iter_mut().zip(indices) {
            *slot = code.name_at(code.cells()[index].name);
        }
        tuple::from_slice(rt, slots)
    })
}

/// Canonical instructions, combining WIDE operands and skipping X payloads.
fn instructions(code: Gc<Code>, mut visit: impl FnMut(Op, [usize; 4], Option<Ins>)) {
    let words = code.canon();
    let mut pc = 0;
    while pc < words.len() {
        let first = words[pc];
        let (core, operands) = if first.op() == Some(Op::WIDE) {
            let wide = Wide::new(first, words[pc + 1]);
            pc += 1;
            (wide.core(), [wide.a(), wide.b(), wide.c(), wide.d()])
        } else {
            (first, [first.a(), first.b(), first.c(), first.d()])
        };
        let op = core.op().expect("verified opcode");
        let x = (op.x_words() != 0).then(|| words[pc + 1]);
        visit(op, operands, x);
        pc += op.words();
    }
}

fn co_consts(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = code(this);
    let mut private = vec![false; code.consts().len()];
    instructions(code, |op, operands, x| {
        if op == Op::MAKE_FUNCTION {
            private[operands[2]] = true;
        }
        if op == Op::MATCH_CLASS {
            private[x.expect("class spec X").bits() as usize] = true;
        }
    });
    rooted(
        rt,
        private.iter().filter(|&&private| !private).count(),
        |rt, slots| {
            for (slot, (_, &value)) in slots.iter_mut().zip(
                code.consts()
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| !private[*index]),
            ) {
                *slot = value;
            }
            tuple::from_slice(rt, slots)
        },
    )
}

fn co_names(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = code(this);
    let names = Gc::<Tuple>::exact(code.names()).expect("code names");
    let mut indices = Vec::new();
    instructions(code, |op, values, x| {
        // LOAD_BUILD_CLASS's synthetic cache key is not a Python name reference.
        if op == Op::LOAD_BUILD_CLASS {
            return;
        }
        let mut add = |role: Role, value: usize| {
            let name = match role {
                Role::Name => Some(tuple::item(names, value)),
                Role::Site(SiteKind::Attr) => Some(code.attr_sites()[value].name),
                Role::Site(SiteKind::Global) => Some(code.global_sites()[value].name),
                _ => None,
            };
            if let Some(name) = name {
                let index = (0..tuple::len(names))
                    .find(|&index| tuple::item(names, index) == name)
                    .expect("site names belong to code");
                if !indices.contains(&index) {
                    indices.push(index);
                }
            }
        };
        let info = op.info();
        match info.operands {
            abi::Operands::Abc { a, b, c } => {
                add(a, values[0]);
                add(b, values[1]);
                add(c, values[2]);
            }
            abi::Operands::Ad { a, d } => {
                add(a, values[0]);
                add(d, values[3]);
            }
        }
        if let Some(role) = info.x {
            add(role, x.expect("X word").bits() as usize);
        }
    });
    rooted(rt, indices.len(), |rt, slots| {
        for (slot, &index) in slots.iter_mut().zip(&indices) {
            *slot = tuple::item(names, index);
        }
        tuple::from_slice(rt, slots)
    })
}

fn co_code(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::NotImplementedError,
        "CPython bytecode is not available for x2 code objects",
    ))
}

fn co_lnotab(rt: &mut Rt, this: Value) -> PyResult<Value> {
    // SAFETY: native methods execute on the VM's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let category = vm.rt.ty(BuiltinType::DeprecationWarning).value(&vm.rt);
    vm.warn(
        category,
        "co_lnotab is deprecated, use co_lines instead.",
        1,
    )?;
    // A CPython-compatible legacy table has no meaningful bytecode offsets here.
    // Do not return an empty table that consumers could mistake for usable data.
    co_code(&mut vm.rt, this)
}

fn position_value(rt: &mut Rt, location: Location) -> PyResult<Value> {
    if location.line == 0 {
        return tuple::from_slice(rt, &[Value::NONE; 4]);
    }
    rooted(rt, 4, |rt, slots| {
        for (slot, value) in slots.iter_mut().zip([
            location.line,
            location.end_line,
            location.col,
            location.end_col,
        ]) {
            *slot = int::from_i64(rt, i64::from(value))?;
        }
        tuple::from_slice(rt, slots)
    })
}

fn co_positions(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = code(this);
    rooted(rt, code.canon().len(), |rt, slots| {
        for (pc, slot) in slots.iter_mut().enumerate() {
            *slot = position_value(rt, code.location(pc as u32))?;
        }
        let positions = tuple::from_slice(rt, slots)?;
        tuple::iter(rt, Gc::<Tuple>::exact(positions).expect("positions tuple"))
    })
}

fn co_lines(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = code(this);
    let length = code.canon().len();
    let mut runs = Vec::new();
    let mut start = 0;
    while start < length {
        let line = code.location(start as u32).line;
        let mut end = start + 1;
        while end < length && code.location(end as u32).line == line {
            end += 1;
        }
        runs.push((start, end, line));
        start = end;
    }
    rooted(rt, runs.len(), |rt, slots| {
        for (slot, &(start, end, line)) in slots.iter_mut().zip(&runs) {
            // VM instructions are four bytes, not CPython's two-byte code units.
            let start = int::from_i64(rt, (start * size_of::<Ins>()) as i64)?;
            let end = int::from_i64(rt, (end * size_of::<Ins>()) as i64)?;
            let line = if line == 0 {
                Value::NONE
            } else {
                int::from_i64(rt, i64::from(line))?
            };
            *slot = tuple::from_slice(rt, &[start, end, line])?;
        }
        let lines = tuple::from_slice(rt, slots)?;
        tuple::iter(rt, Gc::<Tuple>::exact(lines).expect("lines tuple"))
    })
}

fn code_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = code(this);
    let name = Gc::<Str>::downcast(code.name()).expect("code name");
    let filename = Gc::<Str>::downcast(code.filename()).expect("code filename");
    let mut points: Vec<u32> = "<code object "
        .chars()
        .map(u32::from)
        .chain(string::code_points(name))
        .collect();
    points.extend(
        format!(" at 0x{:x}, file \"", this.id())
            .chars()
            .map(u32::from),
    );
    points.extend(string::code_points(filename));
    points.extend(
        format!("\", line {}>", code.first_line())
            .chars()
            .map(u32::from),
    );
    string::from_code_points(rt, &points)
}

static CODE_METHODS: &[MethodDef] = &[
    MethodDef::getset("co_name", co_name, readonly),
    MethodDef::getset("co_qualname", co_qualname, readonly),
    MethodDef::getset("co_filename", co_filename, readonly),
    MethodDef::getset("co_firstlineno", co_firstlineno, readonly),
    MethodDef::getset("co_flags", co_flags, readonly),
    MethodDef::getset("co_argcount", co_argcount, readonly),
    MethodDef::getset("co_posonlyargcount", co_posonlyargcount, readonly),
    MethodDef::getset("co_kwonlyargcount", co_kwonlyargcount, readonly),
    MethodDef::getset("co_nlocals", co_nlocals, readonly),
    MethodDef::getter("co_varnames", co_varnames),
    MethodDef::getter("co_cellvars", co_cellvars),
    MethodDef::getter("co_freevars", co_freevars),
    MethodDef::getset("co_names", co_names, readonly),
    MethodDef::getset("co_consts", co_consts, readonly),
    MethodDef::getset("co_stacksize", co_stacksize, readonly),
    MethodDef::getter("co_code", co_code),
    MethodDef::getter("_co_code_adaptive", co_code),
    MethodDef::getter("co_lnotab", co_lnotab),
    MethodDef::method("co_positions", NativeFn::NoArgs(co_positions)),
    MethodDef::method("co_lines", NativeFn::NoArgs(co_lines)),
    MethodDef::method("__repr__", NativeFn::NoArgs(code_repr)),
];
