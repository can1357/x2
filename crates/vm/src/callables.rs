//! Python-visible function, code and closure-cell attributes.

use core::hash::{Hash, Hasher};

use abi::{Ins, Op, Role, SiteKind, Value, Wide};
use compiler::{CellSource, Location, NameIdx};
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, Name, NativeFn, PyResult, RichOp, Rt, Slot, compare, descr,
    int, intern, mro, number,
};

use crate::call;
use crate::cell::{self, ClosureCell};
use crate::code::{self, Code, CodeReplace};
use crate::function::{self, Function, FunctionEvent, FunctionField};
use crate::module::{self, Module};
use crate::registry::StateKey;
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

fn prepared_code(rt: &mut Rt, this: Value) -> PyResult<Gc<Code>> {
    let code = code(this);
    code::prepare_rt(rt, code)?;
    Ok(code)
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
    let event = match field {
        FunctionField::Defaults => Some(FunctionEvent::ModifyDefaults),
        FunctionField::KwDefaults => Some(FunctionEvent::ModifyKwDefaults),
        FunctionField::QualName => Some(FunctionEvent::ModifyQualname),
        _ => None,
    };
    if let Some(event) = event {
        let shown = if value.is_none() && field != FunctionField::QualName {
            Value::UNBOUND
        } else {
            value
        };
        function::notify(vm, event, function(this), shown);
    }
    function::set_field(vm, function(this), field, value);
    Ok(())
}

fn get_code(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(function(this).shown_code().value(rt))
}

/// `CO_GENERATOR | CO_COROUTINE | CO_ASYNC_GENERATOR`.
const CODE_KIND_FLAGS: u32 = 0x20 | 0x80 | 0x200;

fn set_code(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(code) = value.and_then(Gc::<Code>::downcast) else {
        return Err(rt.raise(Exc::TypeError, "__code__ must be set to a code object"));
    };
    let function = function(this);
    let needed = Gc::<Tuple>::downcast(function.closure()).map_or(0, tuple::len);
    let actual = code.free_count();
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
    let vm = unsafe { VmThread::from_rt(rt) };
    // CPython's `func_set_code`: a generator, coroutine or async-generator flag that differs.
    if function.code().flags() & CODE_KIND_FLAGS != code.flags() & CODE_KIND_FLAGS {
        let category = vm.rt.ty(BuiltinType::DeprecationWarning).value(&vm.rt);
        vm.warn(
            category,
            "Assigning a code object of non-matching type is deprecated (e.g., from a generator \
             to a plain function)",
            1,
        )?;
    }
    function::set_code(vm, function, code)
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
                    "__annotate__() must return a dict, not {}",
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
        values.copy_from_slice(0, &args[..npos]);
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
            values.set(index, args[npos + i]);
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
        let count = code.free_count();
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
    // CPython's `func_memberlist`: read-only members (`types.MemberDescriptorType` is
    // `type(FunctionType.__globals__)`).
    MethodDef::getset("__globals__", field_get::<0>, readonly).as_member(),
    MethodDef::getset("__builtins__", field_get::<1>, readonly).as_member(),
    MethodDef::getset("__defaults__", field_get::<2>, field_set::<2>),
    MethodDef::getset("__kwdefaults__", field_get::<3>, field_set::<3>),
    MethodDef::getset("__closure__", field_get::<4>, readonly).as_member(),
    MethodDef::getset("__name__", field_get::<5>, field_set::<5>),
    MethodDef::getset("__qualname__", field_get::<6>, field_set::<6>),
    MethodDef::getset("__doc__", field_get::<7>, field_set::<7>),
    MethodDef::getset("__module__", field_get::<8>, field_set::<8>),
    MethodDef::getset("__annotate__", field_get::<9>, set_annotate),
    MethodDef::getset("__annotations__", get_annotations, set_annotations),
    MethodDef::getset("__type_params__", field_get::<11>, field_set::<11>),
    objects::typeops::GENERIC_DICT,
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

/// Field `index` (in `types.CodeType` argument order) of a stand-in code object
/// ([`code::new_stand_in`]); `None` for compiled code.
fn stand_in_field(code: Gc<Code>, index: usize) -> Option<Value> {
    code.stand_in().map(|fields| tuple::item(fields, index))
}

macro_rules! code_value_getters {
    ($(($getter:ident, $accessor:ident, $field:expr)),* $(,)?) => { $(
        fn $getter(rt: &mut Rt, this: Value) -> PyResult<Value> {
            let code = prepared_code(rt, this)?;
            Ok(stand_in_field(code, $field).unwrap_or_else(|| code.$accessor()))
        }
    )* };
}
code_value_getters!(
    (co_name, name, 11),
    (co_qualname, qualname, 12),
    (co_filename, filename, 10)
);

macro_rules! code_int_getters {
    ($(($getter:ident, $accessor:ident, $field:expr)),* $(,)?) => { $(
        fn $getter(rt: &mut Rt, this: Value) -> PyResult<Value> {
            let code = prepared_code(rt, this)?;
            if let Some(value) = stand_in_field(code, $field) {
                return Ok(value);
            }
            int::from_i64(rt, code.$accessor() as i64)
        }
    )* };
}
code_int_getters!(
    (co_firstlineno, first_line, 13),
    (co_flags, flags, 5),
    (co_argcount, argcount, 0),
    (co_posonlyargcount, posonly, 1),
    (co_kwonlyargcount, kwonly, 2),
    (co_stacksize, framesize, 4)
);

/// The fixed slots of `co_varnames`, in its order: the parameters (cells included), then the
/// other local slots that do not hold cells.
pub(crate) fn local_slots(code: Gc<Code>) -> impl Iterator<Item = usize> {
    (code.param_base()..code.nlocals()).filter(move |&slot| {
        slot < code.clear_start()
            || !code
                .cells()
                .iter()
                .any(|cell| cell.source.local_slot() == Some(slot as u32))
    })
}

fn co_nlocals(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = prepared_code(rt, this)?;
    if let Some(value) = stand_in_field(code, 3) {
        return Ok(value);
    }
    int::from_i64(rt, local_slots(code).count() as i64)
}

fn co_varnames(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = prepared_code(rt, this)?;
    if let Some(value) = stand_in_field(code, 9) {
        return Ok(value);
    }
    rooted(rt, local_slots(code).count(), |rt, slots| {
        for (output, index) in slots.cells().iter().zip(local_slots(code)) {
            output.set(code.slot_name(index));
        }
        tuple::from_slice(rt, slots)
    })
}

/// The indices into `code.cells()` of `co_cellvars`, in its order: parameter cells by slot,
/// then the others by name.
pub(crate) fn cellvar_indices(code: Gc<Code>) -> Vec<usize> {
    let mut indices: Vec<usize> = code
        .cells()
        .iter()
        .enumerate()
        .filter_map(|(index, cell)| cell.source.local_slot().map(|_| index))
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
    indices
}

/// The indices into `code.cells()` of `co_freevars`, in closure order.
pub(crate) fn freevar_indices(code: Gc<Code>) -> Vec<usize> {
    let mut indices: Vec<usize> = code
        .cells()
        .iter()
        .enumerate()
        .filter_map(|(index, cell)| matches!(cell.source, CellSource::Closure(_)).then_some(index))
        .collect();
    indices.sort_by_key(|&index| match code.cells()[index].source {
        CellSource::Closure(index) => index,
        CellSource::Slot(_) | CellSource::LazySlot(_) => unreachable!(),
    });
    indices
}

fn co_cellvars(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = prepared_code(rt, this)?;
    if let Some(value) = stand_in_field(code, 17) {
        return Ok(value);
    }
    cell_names(rt, code, &cellvar_indices(code))
}

fn co_freevars(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = prepared_code(rt, this)?;
    if let Some(value) = stand_in_field(code, 16) {
        return Ok(value);
    }
    cell_names(rt, code, &freevar_indices(code))
}

fn cell_names(rt: &mut Rt, code: Gc<Code>, indices: &[usize]) -> PyResult<Value> {
    rooted(rt, indices.len(), |rt, slots| {
        for (slot, &index) in slots.cells().iter().zip(indices) {
            slot.set(code.name_at(code.cells()[index].name));
        }
        tuple::from_slice(rt, slots)
    })
}

/// Canonical instructions, combining WIDE operands and skipping X payloads.
pub(crate) fn instructions(code: Gc<Code>, mut visit: impl FnMut(Op, [usize; 4], Option<Ins>)) {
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

/// The `K` indices `co_consts` shows, in order: every constant except the runtime-private
/// ones (`MAKE_FUNCTION` specs, `MATCH_CLASS` patterns).
pub fn visible_consts(code: Gc<Code>) -> Vec<usize> {
    let mut private = vec![false; code.consts().len()];
    instructions(code, |op, operands, x| {
        if op == Op::MAKE_FUNCTION {
            private[operands[2]] = true;
        }
        if matches!(op, Op::MATCH_CLASS | Op::BUILD_DICT_SHAPE) {
            private[x.expect("private descriptor X").bits() as usize] = true;
        }
    });
    (0..private.len())
        .filter(|&index| !private[index])
        .collect()
}

fn co_consts(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = prepared_code(rt, this)?;
    if let Some(value) = stand_in_field(code, 7) {
        return Ok(value);
    }
    let visible = visible_consts(code);
    rooted(rt, visible.len(), |rt, slots| {
        for (slot, &index) in slots.cells().iter().zip(&visible) {
            slot.set(code.consts()[index]);
        }
        tuple::from_slice(rt, slots)
    })
}

/// The indices into the code's names tuple that `co_names` shows, in first-use order: the
/// names of name operands and of attribute and global sites.
pub fn name_indices(code: Gc<Code>) -> Vec<usize> {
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
                Role::Site(SiteKind::Attr) => Some(code.attr_name(value)),
                Role::Site(SiteKind::Global) => Some(code.global_name(value)),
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
    indices
}

fn co_names(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = prepared_code(rt, this)?;
    if let Some(value) = stand_in_field(code, 8) {
        return Ok(value);
    }
    let names = Gc::<Tuple>::exact(code.names()).expect("code names");
    let indices = name_indices(code);
    rooted(rt, indices.len(), |rt, slots| {
        for (slot, &index) in slots.cells().iter().zip(&indices) {
            slot.set(tuple::item(names, index));
        }
        tuple::from_slice(rt, slots)
    })
}

/// `co_code` (and `_co_code_adaptive`): the given bytes of a stand-in or twin, or x2's
/// opaque bytecode ([`opaque_co_code`], ADR 0011). Remember executable code for field round trips.
fn co_code(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = prepared_code(rt, this)?;
    if let Some(value) = stand_in_field(code, 6) {
        if code.twin_original().is_some() {
            // Heap addresses are 16-byte aligned; the remaining bits fit in a small int.
            let key = Value::int((this.addr() >> 4) as i64).expect("aligned code identity");
            remember_handed_out(rt, &HANDED_OUT_TWINS, key, code)?;
        }
        return Ok(value);
    }
    let opaque = opaque_co_code(code);
    rooted(rt, 1, |rt, slots| {
        slots.set(0, objects::bytes::from_bytes(rt, &opaque)?);
        remember_handed_out(rt, &HANDED_OUT, slots[0], code)?;
        Ok(slots[0])
    })
}

/// CPython 3.15's `NOP` opcode: the opcode byte of every unit of x2's opaque `co_code`, so a
/// CPython-format reader decodes only `NOP`s (no jumps, imports or stores) from it.
const CPYTHON_NOP: u8 = 25;

/// The first payload bytes of x2's opaque `co_code`.
const OPAQUE_TAG: &[u8; 4] = b"x2\x01";

/// How many code objects whose `co_code` was read most recently `types.CodeType(...)` maps
/// that `co_code` back to.
const HANDED_OUT_LIMIT: usize = 64;

/// The per-interpreter dict from opaque `co_code` bytes to the code object that handed them
/// out, oldest first, at most [`HANDED_OUT_LIMIT`] entries.
static HANDED_OUT: StateKey = StateKey::new("code.handed_out");

/// A separate bounded registry keyed by twin identity: distinct twins can report identical
/// CPython bytecode, so recovering the native body requires examining the other fields too.
static HANDED_OUT_TWINS: StateKey = StateKey::new("code.handed_out_twins");

/// x2's opaque `co_code` for compiled code (ADR 0011): each payload byte as the argument of
/// a CPython `NOP` unit. The payload is a tag, the canonical code words (little-endian) and a
/// digest of the frame layout, cells and exception table, so two code objects have equal
/// `co_code` exactly when they execute the same instructions the same way.
fn opaque_co_code(code: Gc<Code>) -> Vec<u8> {
    let words = code.canon();
    let mut payload = Vec::with_capacity(OPAQUE_TAG.len() + 4 * words.len() + 8);
    payload.extend_from_slice(OPAQUE_TAG);
    for word in words {
        payload.extend_from_slice(&word.bits().to_le_bytes());
    }
    payload.extend_from_slice(&execution_digest(code).to_le_bytes());
    payload
        .into_iter()
        .flat_map(|byte| [CPYTHON_NOP, byte])
        .collect()
}

/// The canonical code words x2's opaque `co_code` `bytes` carries (ADR 0011);
/// `None` when `bytes` is not opaque bytecode.
pub fn opaque_words(bytes: &[u8]) -> Option<Vec<Ins>> {
    if !bytes.len().is_multiple_of(2) || bytes.iter().step_by(2).any(|&op| op != CPYTHON_NOP) {
        return None;
    }
    let payload: Vec<u8> = bytes.iter().skip(1).step_by(2).copied().collect();
    let body = payload.strip_prefix(OPAQUE_TAG.as_slice())?;
    let body = body.get(..body.len().checked_sub(8)?)?;
    if !body.len().is_multiple_of(4) {
        return None;
    }
    Some(
        body.as_chunks::<4>()
            .0
            .iter()
            .map(|word| Ins::from_bits(u32::from_le_bytes(*word)))
            .collect(),
    )
}

/// FNV-1a: a hash that is the same in every process, so `co_code` is too.
struct Fnv(u64);

impl Hasher for Fnv {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
}

/// A digest of what decides how `code`'s words execute besides the words themselves.
fn execution_digest(code: Gc<Code>) -> u64 {
    let mut hasher = Fnv(0xcbf2_9ce4_8422_2325);
    (
        code.argcount(),
        code.posonly(),
        code.kwonly(),
        code.nlocals(),
        code.framesize(),
        code.param_base(),
        code.locals_slot(),
        code.param_count(),
        code.flags() & LAYOUT_FLAGS,
    )
        .hash(&mut hasher);
    code.cells().hash(&mut hasher);
    code.exceptions().hash(&mut hasher);
    hasher.finish()
}

/// Records that `code` handed out its bytecode (most recent last, the oldest entry dropped
/// past [`HANDED_OUT_LIMIT`]).
fn remember_handed_out(
    rt: &mut Rt,
    state: &'static StateKey,
    key: Value,
    code: Gc<Code>,
) -> PyResult<()> {
    // SAFETY: native methods execute on the VM's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let mut registry = vm.state(state);
    if registry.is_unbound() {
        registry = dict::new(&mut vm.rt)?;
        vm.set_state(state, registry);
    }
    let registry = Gc::<Dict>::exact(registry).expect("the handed-out registry is a dict");
    let rt = &mut vm.rt;
    let value = code.value(rt);
    dict::setitem(rt, registry, key, value)?;
    dict::move_to_end(rt, registry, key, true)?;
    if dict::len(registry) > HANDED_OUT_LIMIT {
        let mut cursor = 0;
        if let Some((oldest, _)) = dict::next_item(registry, &mut cursor) {
            dict::delitem(rt, registry, oldest)?;
        }
    }
    Ok(())
}

/// The code object that recently handed out the opaque `co_code` `bytes`, if any.
fn handed_out(rt: &mut Rt, bytes: Value) -> PyResult<Option<Gc<Code>>> {
    // SAFETY: native methods execute on the VM's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let registry = vm.state(&HANDED_OUT);
    if registry.is_unbound() {
        return Ok(None);
    }
    let registry = Gc::<Dict>::exact(registry).expect("the handed-out registry is a dict");
    Ok(dict::lookup(&mut vm.rt, registry, bytes)?.and_then(Gc::<Code>::downcast))
}

/// Whether these constructor fields round-trip a twin, including fields code equality ignores.
fn same_twin_fields(rt: &mut Rt, twin: Gc<Code>, fields: &[Value; 18]) -> PyResult<bool> {
    let given = twin.stand_in().expect("twin has reported fields");
    // Compare the bytecode first, then the metadata, then (possibly recursive) constants.
    for index in [6, 10, 11, 12, 13, 14, 15, 0, 1, 2, 3, 4, 5, 8, 9, 16, 17, 7] {
        if !constant_equal(rt, tuple::item(given, index), fields[index])? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Copies a recently handed-out twin whose complete field set was passed to `types.CodeType`.
fn handed_out_twin(rt: &mut Rt, fields: &[Value; 18]) -> PyResult<Option<Value>> {
    // SAFETY: native methods execute on the VM's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let registry = vm.state(&HANDED_OUT_TWINS);
    let Some(registry) = Gc::<Dict>::exact(registry) else {
        return Ok(None);
    };
    let mut cursor = 0;
    let rt = &mut vm.rt;
    while let Some((_, value)) = dict::next_item(registry, &mut cursor) {
        let twin = Gc::<Code>::downcast(value).expect("handed-out twin");
        let copy = rooted(rt, 1, |rt, roots| {
            roots.set(0, value);
            if same_twin_fields(rt, twin, fields)? {
                copy_twin(rt, twin).map(Some)
            } else {
                Ok(None)
            }
        })?;
        if copy.is_some() {
            return Ok(copy);
        }
    }
    Ok(None)
}

/// Copies a twin's native body and all its reported fields, without updating any cache.
fn copy_twin(rt: &mut Rt, twin: Gc<Code>) -> PyResult<Value> {
    // SAFETY: native methods execute on the VM's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let code = code::replace(vm, twin, &CodeReplace::default())?;
    Ok(code.value(&vm.rt))
}

/// A variable of a code object in CPython's fast-locals-plus order ([`locals_plus`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LocalPlus {
    /// A frame slot of `co_varnames`: a parameter (possibly also a cell) or a plain local.
    Slot(usize),
    /// An entry of `code.cells()`: a cell variable that is not a parameter, or a free variable.
    Cell(usize),
}

/// CPython's fast-locals-plus order of `code`'s variables (ADR 0094): `co_varnames`, then the
/// cell variables that are not parameters in `co_cellvars` order, then `co_freevars`.
///
/// The
/// index of a variable here is its `_varname_from_oparg` argument.
pub fn locals_plus(code: Gc<Code>) -> Vec<LocalPlus> {
    let mut entries: Vec<LocalPlus> = local_slots(code).map(LocalPlus::Slot).collect();
    entries.extend(
        cellvar_indices(code)
            .into_iter()
            .filter(|&index| {
                !matches!(
                    code.cells()[index].source,
                    CellSource::Slot(slot) if (slot as usize) < code.clear_start()
                )
            })
            .map(LocalPlus::Cell),
    );
    entries.extend(freevar_indices(code).into_iter().map(LocalPlus::Cell));
    entries
}

/// The name of the [`locals_plus`] entry `entry` of `code`.
pub fn local_plus_name(code: Gc<Code>, entry: LocalPlus) -> Value {
    match entry {
        LocalPlus::Slot(slot) => code.slot_name(slot),
        LocalPlus::Cell(index) => code.name_at(code.cells()[index].name),
    }
}

/// `_varname_from_oparg(oparg)`: entry `oparg` of [`locals_plus`] (ADR 0094), the numbering
/// `dis` gives local and cell operands. A twin numbers its CPython `localsplus`
/// ([`twin_locals_plus`], ADR 0181); a stand-in has no variables to number and keeps ADR
/// 0011's refusal.
fn varname_from_oparg(rt: &mut Rt, this: Value, oparg: Value) -> PyResult<Value> {
    let exact = number::index(rt, oparg)?;
    let Some(oparg) = int::to_i64(exact).filter(|&value| i32::try_from(value).is_ok()) else {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C int",
        ));
    };
    let code = prepared_code(rt, this)?;
    if let Some(fields) = code.stand_in() {
        if code.twin_original().is_none() {
            return Err(bytecode_unavailable(rt));
        }
        let names = twin_locals_plus(fields);
        return usize::try_from(oparg)
            .ok()
            .and_then(|index| names.get(index).copied())
            .ok_or_else(|| rt.raise(Exc::IndexError, "tuple index out of range"));
    }
    let entries = locals_plus(code);
    usize::try_from(oparg)
        .ok()
        .and_then(|index| entries.get(index).copied())
        .map_or_else(
            || Err(rt.raise(Exc::IndexError, "tuple index out of range")),
            |entry| Ok(local_plus_name(code, entry)),
        )
}

/// A twin's `co_localsplusnames`, rebuilt from its fields as CPython's `code_new` does:
/// `co_varnames`, then the `co_cellvars` that are not also variables, then `co_freevars`.
fn twin_locals_plus(fields: Gc<Tuple>) -> Vec<Value> {
    let items = |index: usize| {
        let names = Gc::<Tuple>::exact(tuple::item(fields, index)).expect("names tuple");
        (0..tuple::len(names)).map(move |item| tuple::item(names, item))
    };
    let mut names: Vec<Value> = items(9).collect();
    let varnames = names.len();
    for cell in items(17) {
        let text = Gc::<Str>::downcast(cell);
        let shared = names[..varnames].iter().any(|&name| {
            Gc::<Str>::downcast(name)
                .zip(text)
                .is_some_and(|(a, b)| string::compare(a, b).is_eq())
        });
        if !shared {
            names.push(cell);
        }
    }
    names.extend(items(16));
    names
}

/// `co_positions()` of a stand-in or twin: its given line table decoded over its given
/// bytecode, as CPython decodes them (nothing for empty bytecode).
fn given_positions(rt: &mut Rt, fields: Gc<Tuple>) -> PyResult<Value> {
    let (table, first_line, code_units) = given_line_inputs(fields);
    let positions = compiler::cpython::linetable::positions(&table, first_line, code_units);
    rooted(rt, positions.len(), |rt, slots| {
        for (slot, position) in slots.cells().iter().zip(&positions) {
            let mut parts = [Value::NONE; 4];
            for (part, value) in parts.iter_mut().zip(position) {
                if let Some(value) = value {
                    *part = int::from_i64(rt, i64::from(*value))?;
                }
            }
            slot.set(tuple::from_slice(rt, &parts)?);
        }
        let positions = tuple::from_slice(rt, slots)?;
        tuple::iter(rt, Gc::<Tuple>::exact(positions).expect("positions tuple"))
    })
}

/// `co_lines()` of a stand-in or twin: its given line table decoded over its given bytecode.
fn given_lines(rt: &mut Rt, fields: Gc<Tuple>) -> PyResult<Value> {
    let (table, first_line, code_units) = given_line_inputs(fields);
    let lines = compiler::cpython::linetable::lines(&table, first_line, code_units * 2);
    rooted(rt, lines.len(), |rt, slots| {
        for (slot, &(start, end, line)) in slots.cells().iter().zip(&lines) {
            let start = int::from_i64(rt, i64::from(start))?;
            let end = int::from_i64(rt, i64::from(end))?;
            let line = match line {
                Some(line) => int::from_i64(rt, i64::from(line))?,
                None => Value::NONE,
            };
            slot.set(tuple::from_slice(rt, &[start, end, line])?);
        }
        let lines = tuple::from_slice(rt, slots)?;
        tuple::iter(rt, Gc::<Tuple>::exact(lines).expect("lines tuple"))
    })
}

/// The line table, first line and number of code units a stand-in or twin was given.
fn given_line_inputs(fields: Gc<Tuple>) -> (Vec<u8>, i32, usize) {
    let bytes_of = |index: usize| {
        Gc::<objects::bytes::Bytes>::downcast(tuple::item(fields, index))
            .map_or_default(|data| objects::bytes::as_bytes(&data).to_vec())
    };
    let first_line = int::to_i64(tuple::item(fields, 13))
        .and_then(|line| i32::try_from(line).ok())
        .unwrap_or(0);
    (bytes_of(14), first_line, bytes_of(6).len() / 2)
}

/// ADR 0011's refusal of CPython bytecode.
fn bytecode_unavailable(rt: &mut Rt) -> objects::Raised {
    rt.raise(
        Exc::NotImplementedError,
        "CPython bytecode is not available for x2 code objects",
    )
}

fn position_value(rt: &mut Rt, location: Location) -> PyResult<Value> {
    if location == Location::NONE {
        return tuple::from_slice(rt, &[Value::NONE; 4]);
    }
    rooted(rt, 4, |rt, slots| {
        for (slot, value) in slots.cells().iter().zip([
            location.line,
            location.end_line,
            location.col,
            location.end_col,
        ]) {
            slot.set(int::from_i64(rt, i64::from(value))?);
        }
        tuple::from_slice(rt, slots)
    })
}

fn co_positions(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = prepared_code(rt, this)?;
    if let Some(fields) = code.stand_in() {
        return given_positions(rt, fields);
    }
    let shown = code.shown_locations();
    rooted(rt, shown.len(), |rt, slots| {
        for (slot, &location) in slots.cells().iter().zip(&shown) {
            slot.set(position_value(rt, location)?);
        }
        let positions = tuple::from_slice(rt, slots)?;
        tuple::iter(rt, Gc::<Tuple>::exact(positions).expect("positions tuple"))
    })
}

fn co_lines(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = prepared_code(rt, this)?;
    if let Some(fields) = code.stand_in() {
        return given_lines(rt, fields);
    }
    let shown = code.shown_locations();
    let length = shown.len();
    let mut runs = Vec::new();
    let mut start = 0;
    // `None` for a run without a position; a module's prologue is at line 0.
    let line_of = |pc: usize| {
        let location = shown[pc];
        (location != Location::NONE).then_some(location.line)
    };
    while start < length {
        let line = line_of(start);
        let mut end = start + 1;
        while end < length && line_of(end) == line {
            end += 1;
        }
        runs.push((start, end, line));
        start = end;
    }
    rooted(rt, runs.len(), |rt, slots| {
        for (slot, &(start, end, line)) in slots.cells().iter().zip(&runs) {
            // One code word is one two-byte code unit, as in `f_lasti` (ADR 0094).
            let start = int::from_i64(rt, (start * 2) as i64)?;
            let end = int::from_i64(rt, (end * 2) as i64)?;
            let line = match line {
                Some(line) => int::from_i64(rt, i64::from(line))?,
                None => Value::NONE,
            };
            slot.set(tuple::from_slice(rt, &[start, end, line])?);
        }
        let lines = tuple::from_slice(rt, slots)?;
        tuple::iter(rt, Gc::<Tuple>::exact(lines).expect("lines tuple"))
    })
}

/// `co_branches()`: `(source, left, right)` offsets (`f_lasti` units) of the branches
/// `sys.monitoring` reports `BRANCH_LEFT`/`BRANCH_RIGHT` events for (`trace::branches`).
fn co_branches(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = prepared_code(rt, this)?;
    if stand_in_field(code, 0).is_some() {
        return empty_iterator(rt);
    }
    let branches = crate::trace::branches(&code);
    rooted(rt, branches.len(), |rt, slots| {
        for (slot, &(source, left, right)) in slots.cells().iter().zip(&branches) {
            let source = int::from_i64(rt, i64::from(source) * 2)?;
            let left = int::from_i64(rt, i64::from(left) * 2)?;
            let right = int::from_i64(rt, i64::from(right) * 2)?;
            slot.set(tuple::from_slice(rt, &[source, left, right])?);
        }
        let branches = tuple::from_slice(rt, slots)?;
        tuple::iter(rt, Gc::<Tuple>::exact(branches).expect("branches tuple"))
    })
}

/// An iterator over nothing (`co_branches()` of a stand-in or twin, whose bytecode x2 does
/// not run).
fn empty_iterator(rt: &mut Rt) -> PyResult<Value> {
    let empty = tuple::from_slice(rt, &[])?;
    tuple::iter(rt, Gc::<Tuple>::exact(empty).expect("empty tuple"))
}

/// `co_linetable`: a stand-in's given bytes, or the compiled code's shown positions.
fn co_linetable(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = prepared_code(rt, this)?;
    if let Some(value) = stand_in_field(code, 14) {
        return Ok(value);
    }
    objects::bytes::from_bytes(rt, &code.linetable())
}

/// `co_exceptiontable`: a stand-in's given bytes, or empty for x2's own handlers.
fn co_exceptiontable(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = prepared_code(rt, this)?;
    match stand_in_field(code, 15) {
        Some(value) => Ok(value),
        None => objects::bytes::from_bytes(rt, &[]),
    }
}

/// The getters whose values decide code equality, as CPython's `code_richcompare` compares
/// `co_name`, the argument counts, `co_flags`, `co_firstlineno`, `co_names` and the local
/// variable names (`co_qualname`, `co_filename` and `co_stacksize` do not count).
const CODE_EQ_FIELDS: [fn(&mut Rt, Value) -> PyResult<Value>; 10] = [
    co_name,
    co_argcount,
    co_posonlyargcount,
    co_kwonlyargcount,
    co_flags,
    co_firstlineno,
    co_names,
    co_varnames,
    co_cellvars,
    co_freevars,
];

/// `code.__eq__` and `__ne__`: CPython's field comparison over what x2 code objects expose.
///
/// Besides [`CODE_EQ_FIELDS`]: the opaque bytecode (x2's instructions, frame layout, cells and
/// exception table, ADR 0011) stands for `co_code` and `co_exceptiontable`, the position table
/// for `co_linetable`, and `co_consts` compares by CPython's constant keys (`1` differs from
/// `1.0` and `0.0` from `-0.0`; nested code objects compare by fields). A stand-in compares its
/// given fields the same way.
fn code_compare(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    if Gc::<Code>::downcast(other).is_none() || !matches!(op, RichOp::Eq | RichOp::Ne) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let equal = code_equal(rt, this, other)?;
    Ok(Value::from_bool(equal == (op == RichOp::Eq)))
}

fn code_eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    code_compare(rt, this, other, RichOp::Eq)
}

fn code_ne(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    code_compare(rt, this, other, RichOp::Ne)
}

/// Whether the code objects `a` and `b` are equal ([`code_compare`]).
fn code_equal(rt: &mut Rt, a: Value, b: Value) -> PyResult<bool> {
    if a == b {
        return Ok(true);
    }
    let left = prepared_code(rt, a)?;
    let right = prepared_code(rt, b)?;
    match (left.stand_in(), right.stand_in()) {
        (None, None) => {}
        (Some(x), Some(y)) => {
            // `types.CodeType` order; the stack size, file name and qualified name do not count.
            for index in (0..18).filter(|index| ![4, 10, 12].contains(index)) {
                let (p, q) = (tuple::item(x, index), tuple::item(y, index));
                let same = if index == 7 {
                    constants_equal(rt, p, q)?
                } else {
                    values_equal(rt, p, q)?
                };
                if !same {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        _ => return Ok(false),
    }
    if opaque_co_code(left) != opaque_co_code(right) || left.positions() != right.positions() {
        return Ok(false);
    }
    for getter in CODE_EQ_FIELDS {
        let p = getter(rt, a)?;
        let q = rooted(rt, 1, |rt, slots| {
            slots.set(0, p);
            getter(rt, b)
        })?;
        let same = rooted(rt, 2, |rt, slots| {
            slots.set(0, p);
            slots.set(1, q);
            values_equal(rt, p, q)
        })?;
        if !same {
            return Ok(false);
        }
    }
    let (visible_left, visible_right) = (visible_consts(left), visible_consts(right));
    if visible_left.len() != visible_right.len() {
        return Ok(false);
    }
    for (&i, &j) in visible_left.iter().zip(&visible_right) {
        if !constant_equal(rt, left.consts()[i], right.consts()[j])? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `a == b` as a `bool`.
fn values_equal(rt: &mut Rt, a: Value, b: Value) -> PyResult<bool> {
    let result = compare::rich_compare(rt, a, b, RichOp::Eq)?;
    number::truthy(rt, result)
}

/// Two `co_consts` tuples compared constant by constant ([`constant_equal`]).
fn constants_equal(rt: &mut Rt, a: Value, b: Value) -> PyResult<bool> {
    let (Some(x), Some(y)) = (Gc::<Tuple>::downcast(a), Gc::<Tuple>::downcast(b)) else {
        return values_equal(rt, a, b);
    };
    if tuple::len(x) != tuple::len(y) {
        return Ok(false);
    }
    for index in 0..tuple::len(x) {
        if !constant_equal(rt, tuple::item(x, index), tuple::item(y, index))? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// CPython's `_PyCode_ConstantKey` equality: the same exact type, floats and complex numbers
/// bit for bit (so `0.0` and `-0.0` differ), tuples item by item, code objects by fields, and
/// everything else by `==`.
fn constant_equal(rt: &mut Rt, a: Value, b: Value) -> PyResult<bool> {
    if a == b {
        return Ok(true);
    }
    if rt.type_of(a) != rt.type_of(b) {
        return Ok(false);
    }
    if let (Some(x), Some(y)) = (objects::float::value(rt, a), objects::float::value(rt, b)) {
        return Ok(x.to_bits() == y.to_bits());
    }
    if let (Some(x), Some(y)) = (
        objects::complex::parts(rt, a),
        objects::complex::parts(rt, b),
    ) {
        return Ok(x.0.to_bits() == y.0.to_bits() && x.1.to_bits() == y.1.to_bits());
    }
    if Gc::<Tuple>::downcast(a).is_some() {
        return constants_equal(rt, a, b);
    }
    if Gc::<Code>::downcast(a).is_some() {
        return code_equal(rt, a, b);
    }
    values_equal(rt, a, b)
}

/// `code.__hash__`: consistent with [`code_compare`] (from the name, the counts, the flags,
/// the first line and the opaque bytecode, or a stand-in's name, counts and flags).
fn code_hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let code = prepared_code(rt, this)?;
    let mut hasher = Fnv(0xcbf2_9ce4_8422_2325);
    if let Some(fields) = code.stand_in() {
        for index in [0, 1, 2, 5, 13] {
            objects::hashing::hash(rt, tuple::item(fields, index))?.hash(&mut hasher);
        }
        objects::hashing::hash(rt, tuple::item(fields, 11))?.hash(&mut hasher);
    } else {
        objects::hashing::hash(rt, code.name())?.hash(&mut hasher);
        (
            code.argcount(),
            code.posonly(),
            code.kwonly(),
            code.flags(),
            code.first_line(),
        )
            .hash(&mut hasher);
        opaque_co_code(code).hash(&mut hasher);
    }
    // Non-negative, so never the error value -1.
    let hash = i64::try_from(hasher.finish() >> 2).unwrap_or_default();
    int::from_i64(rt, hash)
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
    let line = stand_in_field(code, 13)
        .and_then(int::to_i64)
        .unwrap_or_else(|| i64::from(code.first_line()));
    points.extend(format!("\", line {line}>").chars().map(u32::from));
    string::from_code_points(rt, &points)
}

/// The `co_flags` bits that decide a frame's layout and a call's protocol (`OPTIMIZED`,
/// `NEWLOCALS`, `VARARGS`, `VARKEYWORDS`, `GENERATOR`, `COROUTINE`, `ASYNC_GENERATOR`):
/// `replace` keeps them (ADR 0036).
const LAYOUT_FLAGS: u32 = 0x1 | 0x2 | 0x4 | 0x8 | 0x20 | 0x80 | 0x200;

/// What the argument clinic calls a value's type in "must be X, not Y": `None` for `None`.
fn clinic_type(rt: &Rt, value: Value) -> String {
    if value.is_none() {
        "None".to_owned()
    } else {
        rt.type_name(value).to_string()
    }
}

/// A C `int` argument: `__index__`, then the range check.
fn c_int(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let index = number::index(rt, value)?;
    match int::to_i64(index).filter(|&value| i32::try_from(value).is_ok()) {
        Some(value) => Ok(value),
        None => Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C int",
        )),
    }
}

/// A keyword argument the clinic types as `type_name` (`str`, `tuple`, `bytes`).
fn typed_argument(
    rt: &mut Rt,
    method: &str,
    key: &str,
    value: Value,
    builtin: BuiltinType,
) -> PyResult<Value> {
    if mro::is_subtype(rt.type_of(value), rt.ty(builtin)) {
        return Ok(value);
    }
    let expected = rt.ty(builtin).display_name().to_string();
    let actual = clinic_type(rt, value);
    Err(rt.raise(
        Exc::TypeError,
        format!("{method}() argument '{key}' must be {expected}, not {actual}"),
    ))
}

/// The interned identifier a name tuple of `replace` holds at `index` (CPython's
/// `intern_strings`).
fn replacement_name(rt: &mut Rt, names: Gc<Tuple>, index: usize) -> PyResult<Value> {
    let Some(text) = Gc::<Str>::downcast(tuple::item(names, index)) else {
        return Err(rt.raise(Exc::SystemError, "non-string found in code slot"));
    };
    intern::intern(rt, text)
}

/// A replacement tuple of names that must keep `count` entries.
fn same_length(rt: &mut Rt, key: &str, names: Gc<Tuple>, count: usize, what: &str) -> PyResult<()> {
    if tuple::len(names) == count {
        return Ok(());
    }
    Err(rt.raise(
        Exc::ValueError,
        format!("code.replace(): x2 cannot change the number of {what} ({key} must keep {count})"),
    ))
}

/// The arguments of one `code.replace` call, gathered before anything is built.
#[derive(Default)]
struct Replacement {
    changes: CodeReplace,
    nlocals: Option<i64>,
    consts: Option<Gc<Tuple>>,
    names: Option<Gc<Tuple>>,
    varnames: Option<Gc<Tuple>>,
    freevars: Option<Gc<Tuple>>,
    cellvars: Option<Gc<Tuple>>,
}

/// Reads one keyword argument of `replace` into `replacement`.
fn replace_argument(
    rt: &mut Rt,
    method: &str,
    code: Gc<Code>,
    key: &str,
    value: Value,
    replacement: &mut Replacement,
) -> PyResult<()> {
    let tuple_of = |rt: &mut Rt, value: Value| -> PyResult<Gc<Tuple>> {
        let value = typed_argument(rt, method, key, value, BuiltinType::Tuple)?;
        Ok(Gc::<Tuple>::downcast(value).expect("a tuple"))
    };
    match key {
        "co_name" => {
            replacement.changes.name =
                Some(typed_argument(rt, method, key, value, BuiltinType::Str)?);
        }
        "co_qualname" => {
            replacement.changes.qualname =
                Some(typed_argument(rt, method, key, value, BuiltinType::Str)?);
        }
        "co_filename" => {
            replacement.changes.filename =
                Some(typed_argument(rt, method, key, value, BuiltinType::Str)?);
        }
        "co_firstlineno" => {
            let line = c_int(rt, value)?;
            if line < 1 {
                return Err(rt.raise(Exc::ValueError, "co_firstlineno must be a positive integer"));
            }
            replacement.changes.first_line = Some(line as u32);
        }
        "co_flags" => {
            let flags = c_int(rt, value)? as u32;
            let changed = (flags ^ code.flags()) & LAYOUT_FLAGS;
            if changed != 0 {
                return Err(rt.raise(
                    Exc::ValueError,
                    format!(
                        "code.replace(): x2 cannot change the co_flags bits {changed:#x} of an \
                         existing code object"
                    ),
                ));
            }
            replacement.changes.flags = Some(flags);
        }
        "co_argcount" | "co_posonlyargcount" | "co_kwonlyargcount" => {
            let count = c_int(rt, value)?;
            let current = match key {
                "co_argcount" => code.argcount(),
                "co_posonlyargcount" => code.posonly(),
                _ => code.kwonly(),
            };
            if usize::try_from(count) != Ok(current) {
                return Err(rt.raise(
                    Exc::ValueError,
                    format!("code.replace(): x2 cannot change {key} of an existing code object"),
                ));
            }
        }
        "co_nlocals" => replacement.nlocals = Some(c_int(rt, value)?),
        // CPython's evaluation-stack size: x2 frames are sized by the compiler.
        "co_stacksize" => {
            c_int(rt, value)?;
        }
        "co_consts" => replacement.consts = Some(tuple_of(rt, value)?),
        "co_names" => replacement.names = Some(tuple_of(rt, value)?),
        "co_varnames" => replacement.varnames = Some(tuple_of(rt, value)?),
        "co_freevars" => replacement.freevars = Some(tuple_of(rt, value)?),
        "co_cellvars" => replacement.cellvars = Some(tuple_of(rt, value)?),
        // The opaque bytes this code hands out keep its instructions; anything else is
        // CPython bytecode x2 cannot run (ADR 0011).
        "co_code" => {
            let value = typed_argument(rt, method, key, value, BuiltinType::Bytes)?;
            let same = Gc::<objects::bytes::Bytes>::downcast(value).is_some_and(|given| {
                objects::bytes::as_bytes(&given) == opaque_co_code(code).as_slice()
            });
            if !same {
                return Err(bytecode_unavailable(rt));
            }
        }
        "co_linetable" | "co_exceptiontable" => {
            let value = typed_argument(rt, method, key, value, BuiltinType::Bytes)?;
            if objects::bytes::len(value) == Some(0)
                || (key == "co_linetable"
                    && Gc::<objects::bytes::Bytes>::downcast(value).is_some_and(|given| {
                        code.matches_linetable(objects::bytes::as_bytes(&given))
                    }))
            {
                return Ok(());
            }
            return Err(rt.raise(
                Exc::NotImplementedError,
                format!(
                    "{key}: CPython line and exception tables are not available for x2 code \
                     objects"
                ),
            ));
        }
        _ => {
            return Err(rt.raise(
                Exc::TypeError,
                format!("{method}() got an unexpected keyword argument '{key}'"),
            ));
        }
    }
    Ok(())
}

/// Checks a replacement `co_consts` and records which `K` entries it overwrites.
///
/// x2 instructions index `K` directly, so the tuple keeps its length, and the constants the
/// runtime reads structurally keep their kind: a nested code object (its `MAKE_FUNCTION`
/// passes its closure) stays a code object with as many free variables, and a `CALL_KW`
/// keyword-name tuple or a template's strings tuple stays a tuple of as many `str`.
fn replacement_consts(rt: &mut Rt, code: Gc<Code>, consts: Gc<Tuple>) -> PyResult<Vec<usize>> {
    let visible = visible_consts(code);
    if tuple::len(consts) != visible.len() {
        let count = visible.len();
        return Err(rt.raise(
            Exc::ValueError,
            format!(
                "code.replace(): x2 cannot change the number of constants (co_consts must \
                 keep {count})"
            ),
        ));
    }
    let mut string_tuples: Vec<usize> = Vec::new();
    instructions(code, |op, _, x| {
        if op == Op::BUILD_TEMPLATE {
            string_tuples.push(x.expect("template strings X").bits() as usize);
        }
    });
    for (item, &index) in visible.iter().enumerate() {
        let old = code.consts()[index];
        let new = tuple::item(consts, item);
        if new == old {
            continue;
        }
        if let Some(old) = Gc::<Code>::downcast(old) {
            let count = old.free_count();
            if Gc::<Code>::downcast(new).is_none_or(|new| new.free_count() != count) {
                return Err(rt.raise(
                    Exc::ValueError,
                    format!(
                        "code.replace(): co_consts[{item}] must stay a code object with {count} \
                         free variables"
                    ),
                ));
            }
            continue;
        }
        let names = (0..code.call_site_count()).any(|site| code.call_kwnames(site) == old)
            || string_tuples.contains(&index);
        if names {
            let count = Gc::<Tuple>::exact(old).map_or(0, tuple::len);
            let valid = Gc::<Tuple>::exact(new).is_some_and(|new| {
                tuple::len(new) == count
                    && (0..count).all(|i| Gc::<Str>::downcast(tuple::item(new, i)).is_some())
            });
            if !valid {
                return Err(rt.raise(
                    Exc::ValueError,
                    format!("code.replace(): co_consts[{item}] must stay a tuple of {count} str"),
                ));
            }
        }
    }
    Ok(visible)
}

/// Builds the names tuple and the slot and cell names of a replacement: `co_names` entries
/// are renamed in place (a local or cell sharing one keeps its old name at a new position),
/// renamed locals and cells get new entries at the end.
fn replacement_names(rt: &mut Rt, code: Gc<Code>, replacement: &mut Replacement) -> PyResult<()> {
    let locals: Vec<usize> = local_slots(code).collect();
    let old = Gc::<Tuple>::exact(code.names()).expect("code names");
    let renamed = [
        replacement.varnames,
        replacement.freevars,
        replacement.cellvars,
    ]
    .iter()
    .flatten()
    .map(|&names| tuple::len(names))
    .sum::<usize>()
        + replacement.names.map_or(0, tuple::len);
    let mut slot_names = code.slot_names().to_vec();
    let mut cells = code.cells().to_vec();
    let names = rooted(rt, tuple::len(old) + renamed, |rt, slots| {
        let mut used = tuple::len(old);
        for (index, slot) in slots.cells()[..used].iter().enumerate() {
            slot.set(tuple::item(old, index));
        }
        if let Some(names) = replacement.names {
            for (item, &index) in name_indices(code).iter().enumerate() {
                let new = replacement_name(rt, names, item)?;
                if new == slots[index] {
                    continue;
                }
                let moved = NameIdx::new(used as u32);
                let mut shared = false;
                for name in slot_names
                    .iter_mut()
                    .chain(cells.iter_mut().map(|cell| &mut cell.name))
                {
                    if name.index() == index {
                        *name = moved;
                        shared = true;
                    }
                }
                if shared {
                    slots.set(used, slots[index]);
                    used += 1;
                }
                slots.set(index, new);
            }
        }
        let mut targets: Vec<(Gc<Tuple>, Vec<&mut NameIdx>)> = Vec::new();
        if let Some(names) = replacement.varnames {
            let mut chosen = Vec::new();
            for (slot, name) in slot_names.iter_mut().enumerate() {
                if locals.contains(&slot) {
                    chosen.push(name);
                }
            }
            targets.push((names, chosen));
        }
        let cellvars = cellvar_indices(code);
        let freevars = freevar_indices(code);
        let mut cell_refs: Vec<Option<&mut NameIdx>> =
            cells.iter_mut().map(|cell| Some(&mut cell.name)).collect();
        let renamed_cells = [
            (replacement.freevars, &freevars),
            (replacement.cellvars, &cellvars),
        ];
        for (names, order) in renamed_cells {
            if let Some(names) = names {
                let chosen = order
                    .iter()
                    .map(|&index| cell_refs[index].take().expect("each cell is listed once"))
                    .collect();
                targets.push((names, chosen));
            }
        }
        for (names, chosen) in targets {
            for (item, target) in chosen.into_iter().enumerate() {
                let new = replacement_name(rt, names, item)?;
                if new == slots[target.index()] {
                    continue;
                }
                slots.set(used, new);
                *target = NameIdx::new(used as u32);
                used += 1;
            }
        }
        tuple::from_slice(rt, &slots[..used])
    })?;
    replacement.changes.names = Some(names);
    replacement.changes.slot_names = Some(slot_names);
    replacement.changes.cells = Some(cells);
    Ok(())
}

/// `code.replace(**kwargs)` and `code.__replace__(**kwargs)` (`copy.replace`): a new code
/// object with the given fields replaced, which runs like the original (ADR 0036 lists what
/// x2 cannot replace).
fn replace_code(
    rt: &mut Rt,
    method: &str,
    this: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    let keywords = Gc::<Tuple>::downcast(kwnames);
    let count = keywords.map_or(0, tuple::len);
    if args.len() > count {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{method}() takes no positional arguments"),
        ));
    }
    let code = prepared_code(rt, this)?;
    if let Some(fields) = code.stand_in() {
        return replace_stand_in(rt, method, code, fields, args, kwnames);
    }
    let mut replacement = Replacement::default();
    for (index, &value) in args.iter().enumerate() {
        let key = keywords.map_or(Value::NONE, |names| tuple::item(names, index));
        let key = Gc::<Str>::downcast(key)
            .expect("keyword names are str")
            .to_string();
        replace_argument(rt, method, code, &key, value, &mut replacement)?;
    }
    finish_replace(rt, code, replacement)
}

/// Checks the gathered `replacement` of compiled `code` and builds the new code object.
fn finish_replace(rt: &mut Rt, code: Gc<Code>, mut replacement: Replacement) -> PyResult<Value> {
    // CPython's checks first (`_PyCode_Validate`, `co_nlocals` defaulting to the current
    // count), then x2's: the frame layout keeps its number of slots.
    let locals = local_slots(code).count();
    let varnames = replacement.varnames.map_or(locals, tuple::len);
    if varnames < code.param_count() {
        return Err(rt.raise(Exc::ValueError, "code: co_varnames is too small"));
    }
    let nlocals = replacement.nlocals.unwrap_or(locals as i64);
    if usize::try_from(nlocals) != Ok(varnames) {
        return Err(rt.raise(Exc::ValueError, "code: co_nlocals != len(co_varnames)"));
    }
    for (names, count, what, key) in [
        (
            replacement.names,
            name_indices(code).len(),
            "names",
            "co_names",
        ),
        (
            replacement.varnames,
            locals,
            "local variables",
            "co_varnames",
        ),
        (
            replacement.freevars,
            freevar_indices(code).len(),
            "free variables",
            "co_freevars",
        ),
        (
            replacement.cellvars,
            cellvar_indices(code).len(),
            "cell variables",
            "co_cellvars",
        ),
    ] {
        if let Some(names) = names {
            same_length(rt, key, names, count, what)?;
        }
    }
    if let Some(consts) = replacement.consts {
        let indices = replacement_consts(rt, code, consts)?;
        replacement.changes.consts = Some((consts.value(rt), indices));
    }
    if replacement.names.is_some()
        || replacement.varnames.is_some()
        || replacement.freevars.is_some()
        || replacement.cellvars.is_some()
    {
        replacement_names(rt, code, &mut replacement)?;
    }
    // SAFETY: native methods execute on the VM's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let changes = &replacement.changes;
    let copy = code::replace(vm, code, changes)?;
    // A name-only copy can still use the source's CPython instructions: both
    // instruction streams only need the corresponding name operands rebound.
    let source = code.name_source();
    if (replacement.names.is_some() || source.is_some())
        && replacement.varnames.is_none()
        && replacement.freevars.is_none()
        && replacement.cellvars.is_none()
        && changes.consts.is_none()
        && changes.name.is_none()
        && changes.qualname.is_none()
        && changes.filename.is_none()
        && changes.first_line.is_none()
        && changes.flags.is_none()
    {
        Code::set_name_source(copy, &vm.rt, source.unwrap_or(code));
    }
    Ok(copy.value(&vm.rt))
}

fn code_replace(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    replace_code(rt, "replace", this, args, kwnames)
}

fn code_dunder_replace(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    replace_code(rt, "__replace__", this, args, kwnames)
}

/// The `types.CodeType` arguments in order, as `code.replace` names them.
const CODE_FIELDS: [&str; 18] = [
    "co_argcount",
    "co_posonlyargcount",
    "co_kwonlyargcount",
    "co_nlocals",
    "co_stacksize",
    "co_flags",
    "co_code",
    "co_consts",
    "co_names",
    "co_varnames",
    "co_filename",
    "co_name",
    "co_qualname",
    "co_firstlineno",
    "co_linetable",
    "co_exceptiontable",
    "co_freevars",
    "co_cellvars",
];

/// What the argument clinic requires of each `types.CodeType` argument.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CodeField {
    /// A C `int` (`__index__`).
    Int,
    /// A `bytes`.
    Bytes,
    /// A `tuple`.
    Tuple,
    /// A `str`.
    Str,
}

const CODE_FIELD_KINDS: [CodeField; 18] = [
    CodeField::Int,
    CodeField::Int,
    CodeField::Int,
    CodeField::Int,
    CodeField::Int,
    CodeField::Int,
    CodeField::Bytes,
    CodeField::Tuple,
    CodeField::Tuple,
    CodeField::Tuple,
    CodeField::Str,
    CodeField::Str,
    CodeField::Str,
    CodeField::Int,
    CodeField::Bytes,
    CodeField::Bytes,
    CodeField::Tuple,
    CodeField::Tuple,
];

/// CPython's message for an invalid combination `_PyCode_Validate` rejects.
const CODE_BAD_CALL: &str = "Objects/codeobject.c:465: bad argument to internal function";

/// Checks the 18 `types.CodeType` fields with `code_new_impl` and `_PyCode_Validate`'s
/// messages, canonicalising integer arguments through `__index__`.
fn validate_code_fields(rt: &mut Rt, fields: &mut [Value; 18]) -> PyResult<[i64; 18]> {
    let mut ints = [0_i64; 18];
    for (index, kind) in CODE_FIELD_KINDS.iter().enumerate() {
        let value = fields[index];
        let wanted = match kind {
            CodeField::Int => {
                let exact = number::index(rt, value)?;
                let Some(small) = int::to_i64(exact).filter(|n| i32::try_from(*n).is_ok()) else {
                    return Err(rt.raise(
                        Exc::OverflowError,
                        "Python int too large to convert to C int",
                    ));
                };
                ints[index] = small;
                fields[index] = exact;
                continue;
            }
            CodeField::Bytes => ("bytes", BuiltinType::Bytes),
            CodeField::Tuple => ("tuple", BuiltinType::Tuple),
            CodeField::Str => ("str", BuiltinType::Str),
        };
        if !mro::is_subtype(rt.type_of(value), rt.ty(wanted.1)) {
            let actual = clinic_type(rt, value);
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "code() argument {} must be {}, not {actual}",
                    index + 1,
                    wanted.0
                ),
            ));
        }
    }
    for (index, what) in [
        (0, "argcount"),
        (1, "posonlyargcount"),
        (2, "kwonlyargcount"),
        (3, "nlocals"),
    ] {
        if ints[index] < 0 {
            return Err(rt.raise(
                Exc::ValueError,
                format!("code: {what} must not be negative"),
            ));
        }
    }
    let tuple_at = |fields: &[Value; 18], index: usize| {
        Gc::<Tuple>::downcast(fields[index]).expect("checked above")
    };
    for index in [8, 9, 16, 17] {
        let names = tuple_at(fields, index);
        for item in tuple::as_slice(&names) {
            if Gc::<Str>::downcast(*item).is_none() {
                let actual = rt.type_name(*item);
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("name tuples must contain only strings, not '{actual}'"),
                ));
            }
        }
    }
    let [argcount, posonly, kwonly, nlocals, stacksize, flags, ..] = ints;
    if argcount < posonly || stacksize < 0 || flags < 0 {
        return Err(rt.raise(Exc::SystemError, CODE_BAD_CALL));
    }
    let code_length = objects::bytes::len(fields[6]).unwrap_or(0);
    if code_length % 2 != 0 {
        return Err(rt.raise(Exc::ValueError, "code: co_code is malformed"));
    }
    let varnames = i64::try_from(tuple::len(tuple_at(fields, 9))).unwrap_or(i64::MAX);
    let total = argcount + kwonly + i64::from(flags & 0x4 != 0) + i64::from(flags & 0x8 != 0);
    if varnames < total {
        return Err(rt.raise(Exc::ValueError, "code: co_varnames is too small"));
    }
    if nlocals != varnames {
        return Err(rt.raise(Exc::ValueError, "code: co_nlocals != len(co_varnames)"));
    }
    Ok(ints)
}

/// Constructs an executable copy for known bytecode; otherwise only empty or all-zero
/// CPython bytecode can construct a stand-in (ADR 0011).
fn code_from_fields(
    rt: &mut Rt,
    mut fields: [Value; 18],
    source_twin: Option<Gc<Code>>,
) -> PyResult<Value> {
    let ints = validate_code_fields(rt, &mut fields)?;
    if let Some(twin) = source_twin
        && same_twin_fields(rt, twin, &fields)?
    {
        return copy_twin(rt, twin);
    }
    // x2's opaque bytecode, read from a code object: the fields applied to that code object
    // as `replace` applies them (`types.CodeType(*[getattr(c, name) for name in ...])`).
    if let Some(original) = handed_out(rt, fields[6])? {
        let mut replacement = Replacement::default();
        for (key, &value) in CODE_FIELDS.iter().zip(&fields) {
            replace_argument(rt, "code", original, key, value, &mut replacement)?;
        }
        return finish_replace(rt, original, replacement);
    }
    if let Some(twin) = handed_out_twin(rt, &fields)? {
        return Ok(twin);
    }
    // Empty or all-zero bytecode (CPython `CACHE` entries: Cython's carrier for its line
    // table) builds a stand-in; real CPython bytecode is refused (ADR 0011).
    let carrier = Gc::<objects::bytes::Bytes>::downcast(fields[6]).is_some_and(|code| {
        objects::bytes::as_bytes(&code)
            .iter()
            .all(|&byte| byte == 0)
    });
    if !carrier {
        return Err(bytecode_unavailable(rt));
    }
    new_stand_in(rt, fields, ints)
}

fn new_stand_in(rt: &mut Rt, mut fields: [Value; 18], ints: [i64; 18]) -> PyResult<Value> {
    if ints[4] == 0 {
        fields[4] = Value::int(1).expect("small int");
    }
    let names = tuple::from_slice(rt, &fields)?;
    let unsigned = |value: i64| u32::try_from(value).unwrap_or(0);
    let spec = code::StandIn {
        argcount: unsigned(ints[0]),
        posonly: unsigned(ints[1]),
        kwonly: unsigned(ints[2]),
        flags: unsigned(ints[5]),
        first_line: ints[13],
        filename: fields[10],
        name: fields[11],
        qualname: fields[12],
        fields: names,
    };
    // SAFETY: native methods execute on the VM's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let code = code::new_stand_in(vm, &spec)?;
    Ok(code.value(&vm.rt))
}

/// Restores reported code fields from `marshal`, independently of the handed-out registry.
///
/// Without a native body these bytes are display-only; with one they describe a twin of
/// that already decoded code object. The reporting fields never supply native instructions.
pub fn unmarshal_code_fields(rt: &mut Rt, tuple: Gc<Tuple>, twin: bool) -> PyResult<Value> {
    if tuple::len(tuple) != CODE_FIELDS.len() + usize::from(twin) {
        return Err(rt.raise(Exc::ValueError, "bad marshal data (invalid code object fields)"));
    }
    let mut fields = core::array::from_fn(|index| tuple::item(tuple, index));
    let ints = validate_code_fields(rt, &mut fields)?;
    if !twin {
        return new_stand_in(rt, fields, ints);
    }
    let original = tuple::item(tuple, code::TWIN_ORIGINAL);
    let Some(original) = Gc::<Code>::downcast(original) else {
        return Err(rt.raise(Exc::ValueError, "bad marshal data (invalid twin body)"));
    };
    code::prepare_rt(rt, original)?;
    if original.twin_original().is_some() {
        return Err(rt.raise(Exc::ValueError, "bad marshal data (invalid twin body)"));
    }
    // SAFETY: marshal reads code fields on the VM's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let twin = code::build_twin(vm, original, &fields)?;
    Ok(twin.value(&vm.rt))
}

/// `code.replace(**kwargs)` of a stand-in or a twin (CPython validates the result as it
/// validates `types.CodeType`). An unchanged twin keeps its executable body.
fn replace_stand_in(
    rt: &mut Rt,
    method: &str,
    code: Gc<Code>,
    fields: Gc<Tuple>,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    let mut values = [Value::NONE; 18];
    for (index, value) in values.iter_mut().enumerate() {
        *value = tuple::item(fields, index);
    }
    let keywords = Gc::<Tuple>::downcast(kwnames);
    for (index, &value) in args.iter().enumerate() {
        let key = keywords.map_or(Value::NONE, |names| tuple::item(names, index));
        let key = Gc::<Str>::downcast(key).map_or_default(|key| key.to_string());
        let Some(position) = CODE_FIELDS.iter().position(|field| *field == key) else {
            return Err(rt.raise(
                Exc::TypeError,
                format!("{method}() got an unexpected keyword argument '{key}'"),
            ));
        };
        values[position] = value;
    }
    code_from_fields(rt, values, code.twin_original().map(|_| code))
}

/// `types.CodeType(...)`: CPython's argument checks and the applicable round trip or
/// stand-in from ADRs 0011 and 0181.
fn code_new(rt: &mut Rt, _class: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    if Gc::<Tuple>::downcast(kwnames).is_some_and(|names| tuple::len(names) != 0) {
        return Err(rt.raise(Exc::TypeError, "code() takes no keyword arguments"));
    }
    let count = args.len();
    if count < 16 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("code expected at least 16 arguments, got {count}"),
        ));
    }
    if count > 18 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("code expected at most 18 arguments, got {count}"),
        ));
    }
    let empty = tuple::from_slice(rt, &[])?;
    let mut fields = [empty; 18];
    fields[..count].copy_from_slice(args);
    code_from_fields(rt, fields, None)
}

static CODE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(code_new)),
    MethodDef::method("replace", NativeFn::Keywords(code_replace)),
    MethodDef::method("__replace__", NativeFn::Keywords(code_dunder_replace)),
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
    MethodDef::method("_varname_from_oparg", NativeFn::OneArg(varname_from_oparg)),
    MethodDef::getter("co_linetable", co_linetable),
    MethodDef::getter("co_exceptiontable", co_exceptiontable),
    MethodDef::method("co_positions", NativeFn::NoArgs(co_positions)),
    MethodDef::method("co_lines", NativeFn::NoArgs(co_lines)),
    MethodDef::method("co_branches", NativeFn::NoArgs(co_branches)),
    MethodDef::method("__repr__", NativeFn::NoArgs(code_repr)),
    MethodDef::method("__eq__", NativeFn::OneArg(code_eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(code_ne)),
    MethodDef::method("__hash__", NativeFn::NoArgs(code_hash)),
];
