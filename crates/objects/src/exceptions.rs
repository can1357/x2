//! Builtin exceptions, lazy materialisation, chaining and exception groups.

mod constructors;
mod groups;
mod members;
mod pickle;
mod special;

use abi::{GcHeader, ObjKind, RootRange, Value};
use gc::Tracer;

use crate::attribute;
use crate::call;
use crate::container;
use crate::dict::{self, Dict};
use crate::error::{ErrArg, Exc, PyResult};
use crate::int;
use crate::layout::{Gc, HeapObject, ValueCell};
use crate::list::{self, List};
use crate::mro;
use crate::names::Name;
use crate::registry::BuiltinType;
use crate::repr;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{InstanceLayout, MethodDef, NativeFn, Type};

/// Storage shared by all exception classes; type-specific members reuse `detail` cells.
#[repr(C)]
pub struct Exception {
    header: GcHeader,
    args: ValueCell,
    traceback: ValueCell,
    cause: ValueCell,
    context: ValueCell,
    suppress_context: ValueCell,
    detail: [ValueCell; 9],
}

// SAFETY: repr(C), header first, zero-valid cells, fixed size, every edge traced here.
unsafe impl HeapObject for Exception {
    const KIND: ObjKind = ObjKind::Exception;

    fn trace(&self, tracer: &mut Tracer) {
        for cell in [
            &self.args,
            &self.traceback,
            &self.cause,
            &self.context,
            &self.suppress_context,
        ] {
            tracer.value(cell.get());
        }
        for cell in &self.detail {
            tracer.value(cell.get());
        }
    }
}

/// Registers exception storage, builtin layouts and namespaces, and emergency `MemoryError`.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<Exception>();
    for &exc in Exc::ALL {
        let id = exc.builtin();
        rt.set_builtin_layout(
            id,
            InstanceLayout {
                kind: Some(ObjKind::Exception),
                fields: 1,
                dict_field: 0,
                basic_size: size_of::<Exception>() as u32,
            },
        );
        let methods = match id {
            BuiltinType::BaseException => BASE_METHODS,
            BuiltinType::BaseExceptionGroup => groups::METHODS,
            BuiltinType::StopIteration => special::STOP_METHODS,
            BuiltinType::SystemExit => special::EXIT_METHODS,
            BuiltinType::OSError => special::OS_METHODS,
            BuiltinType::ImportError => special::IMPORT_METHODS,
            BuiltinType::NameError => special::NAME_METHODS,
            BuiltinType::AttributeError => special::ATTRIBUTE_METHODS,
            BuiltinType::SyntaxError => special::SYNTAX_METHODS,
            BuiltinType::UnicodeEncodeError => special::ENCODE_METHODS,
            BuiltinType::UnicodeDecodeError => special::DECODE_METHODS,
            BuiltinType::UnicodeTranslateError => special::TRANSLATE_METHODS,
            BuiltinType::KeyError => KEY_METHODS,
            _ => constructors::methods(id),
        };
        rt.set_builtin_methods(id, methods);
    }
    let class = rt.ty(BuiltinType::MemoryError);
    let empty = rt.consts.empty_tuple;
    let emergency = allocate(rt, class, empty)?;
    rt.consts.memory_error = emergency.value(rt);
    Ok(())
}

/// Constructs a lazy error without using builtin slot tables; emergency memory errors never allocate.
pub fn materialize(rt: &mut Rt, class: Gc<Type>, arg: ErrArg) -> PyResult<Value> {
    if class == rt.ty(BuiltinType::MemoryError) {
        return Ok(rt.consts.memory_error);
    }
    match arg {
        ErrArg::Empty => construct(rt, class, &[]),
        ErrArg::Static(message) => {
            let message = string::from_str(rt, message)?;
            construct(rt, class, &[message])
        }
        ErrArg::Text(message) => {
            let message = string::from_str(rt, &message)?;
            construct(rt, class, &[message])
        }
        ErrArg::Value(value) => construct(rt, class, &[value]),
        ErrArg::Args(args) => {
            let Some(args_tuple) = Gc::<Tuple>::downcast(args) else {
                return Err(rt.raise(Exc::TypeError, "exception arguments must be a tuple"));
            };
            with_values(rt, tuple::len(args_tuple), |rt, values| {
                for (index, slot) in values.iter_mut().enumerate() {
                    *slot = item(rt, args, index)?;
                }
                construct(rt, class, values)
            })
        }
    }
}

fn construct(rt: &mut Rt, class: Gc<Type>, args: &[Value]) -> PyResult<Value> {
    let callable = class.value(rt);
    if class.builtin.get().is_none() {
        return call::call(rt, callable, args, Value::NONE);
    }
    if is_subtype(rt, class, BuiltinType::BaseExceptionGroup) {
        return groups::new(rt, callable, args, Value::NONE);
    }
    if is_subtype(rt, class, BuiltinType::OSError) {
        return special::os_new(rt, callable, args, Value::NONE);
    }
    let empty = rt.consts.empty_tuple;
    let instance = allocate(rt, class, empty)?;
    special::initialize(rt, instance, args, Value::NONE)?;
    Ok(instance.value(rt))
}

fn allocate(rt: &mut Rt, class: Gc<Type>, args: Value) -> PyResult<Gc<Exception>> {
    let instance = rt.alloc::<Exception>(class, size_of::<Exception>())?;
    instance.args.set(rt, instance, args);
    instance.traceback.set_immediate(Value::NONE);
    instance.cause.set_immediate(Value::NONE);
    instance.context.set_immediate(Value::NONE);
    instance.suppress_context.set_immediate(Value::FALSE);
    for cell in &instance.detail {
        cell.set_immediate(Value::UNBOUND);
    }
    if is_subtype(rt, class, BuiltinType::UnicodeError) {
        instance.detail[2].set_immediate(small_int(0));
        instance.detail[3].set_immediate(small_int(0));
    }
    Ok(instance)
}

fn receiver(value: Value) -> Gc<Exception> {
    Gc::<Exception>::downcast(value).expect("exception descriptor checked its receiver")
}

fn is_subtype(rt: &Rt, class: Gc<Type>, base: BuiltinType) -> bool {
    if class == rt.ty(base) {
        return true;
    }
    // Before typeops bootstrap, builtin MRO tuples do not exist yet.
    if let Some(id) = class.builtin.get() {
        return builtin_subtype(id, base);
    }
    mro::is_subtype(class, rt.ty(base))
}

fn builtin_subtype(id: BuiltinType, base: BuiltinType) -> bool {
    id == base
        || id
            .spec()
            .bases
            .iter()
            .any(|&parent| builtin_subtype(parent, base))
}

fn base_new(rt: &mut Rt, class: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    constructors::new_for_type(rt, class, args, kwnames, BuiltinType::BaseException)
}

fn base_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    reject_keywords(rt, this, kwnames)?;
    let args = tuple::from_slice(rt, args)?;
    let instance = receiver(this);
    instance.args.set(rt, instance, args);
    Ok(Value::NONE)
}

fn base_str(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let args = receiver(this).args.get();
    let count = tuple::len(Gc::<Tuple>::downcast(args).expect("args is always a tuple"));
    match count {
        0 => Ok(rt.consts.empty_str),
        1 => {
            let arg = item(rt, args, 0)?;
            repr::to_str(rt, arg)
        }
        _ => repr::repr(rt, args),
    }
}

fn base_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let args = receiver(this).args.get();
    let count = tuple::len(Gc::<Tuple>::downcast(args).expect("args is always a tuple"));
    let name = rt.type_name(this).to_string();
    let mut text = Vec::new();
    push_text(&mut text, &name);
    text.push(u32::from(b'('));
    for index in 0..count {
        if index != 0 {
            push_text(&mut text, ", ");
        }
        let arg = item(rt, args, index)?;
        let arg = repr::repr(rt, arg)?;
        push_value(&mut text, arg);
    }
    text.push(u32::from(b')'));
    string::from_code_points(rt, &text)
}

fn key_str(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let args = receiver(this).args.get();
    if tuple::len(Gc::<Tuple>::downcast(args).expect("args is a tuple")) == 1 {
        let key = item(rt, args, 0)?;
        return repr::repr(rt, key);
    }
    base_str(rt, this)
}

fn with_traceback(rt: &mut Rt, this: Value, traceback: Value) -> PyResult<Value> {
    set_traceback(rt, this, Some(traceback))?;
    Ok(this)
}

fn add_note(rt: &mut Rt, this: Value, note: Value) -> PyResult<Value> {
    if Gc::<Str>::downcast(note).is_none() {
        let name = if note.is_none() {
            "None".to_owned()
        } else {
            rt.type_name(note).to_string()
        };
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("add_note() argument must be str, not {name}"),
        ));
    }
    let notes_name = rt.name(Name::Notes);
    let notes = if let Some(notes) = attribute::getattr_opt(rt, this, notes_name)? {
        notes
    } else {
        let notes = list::from_slice(rt, &[])?;
        attribute::setattr(rt, this, notes_name, notes)?;
        notes
    };
    if Gc::<List>::downcast(notes).is_none() {
        return Err(rt.raise(Exc::TypeError, "Cannot add note: __notes__ is not a list"));
    }
    let singleton = tuple::from_slice(rt, &[note])?;
    list::extend(
        rt,
        Gc::<List>::downcast(notes).expect("checked list"),
        singleton,
    )?;
    Ok(Value::NONE)
}

fn get_args(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(receiver(this).args.get())
}

fn set_args(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let value = required(rt, value, "args")?;
    let args = iterable_tuple(rt, value)?;
    let instance = receiver(this);
    instance.args.set(rt, instance, args);
    Ok(())
}

fn get_dict(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let instance = receiver(this);
    let index = usize::from(instance.ty().layout().dict_field);
    let value = instance.fields().get(index);
    if !value.is_unbound() {
        return Ok(value);
    }
    let value = dict::new(rt)?;
    instance.fields().set(rt, index, value);
    Ok(value)
}

fn set_dict(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "cannot delete __dict__"));
    };
    if Gc::<Dict>::downcast(value).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "__dict__ must be set to a dictionary, not a '{}'",
                rt.type_name(value)
            ),
        ));
    }
    let instance = receiver(this);
    instance
        .fields()
        .set(rt, usize::from(instance.ty().layout().dict_field), value);
    Ok(())
}

fn get_traceback(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(receiver(this).traceback.get())
}

fn set_traceback(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let value = required(rt, value, "__traceback__")?;
    if !value.is_none()
        && !rt
            .traceback_type
            .is_some_and(|ty| mro::is_subtype(rt.type_of(value), ty))
    {
        return Err(rt.raise(Exc::TypeError, "__traceback__ must be a traceback or None"));
    }
    let instance = receiver(this);
    instance.traceback.set(rt, instance, value);
    Ok(())
}

fn get_cause(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(receiver(this).cause.get())
}

fn set_cause(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let value = required(rt, value, "__cause__")?;
    check_chain(rt, value, "cause")?;
    let instance = receiver(this);
    instance.cause.set(rt, instance, value);
    instance.suppress_context.set_immediate(Value::TRUE);
    Ok(())
}

fn get_context(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(receiver(this).context.get())
}

fn set_context(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let value = required(rt, value, "__context__")?;
    check_chain(rt, value, "context")?;
    let instance = receiver(this);
    instance.context.set(rt, instance, value);
    Ok(())
}

fn check_chain(rt: &mut Rt, value: Value, kind: &str) -> PyResult<()> {
    if value.is_none() || Gc::<Exception>::downcast(value).is_some() {
        return Ok(());
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!("exception {kind} must be None or derive from BaseException"),
    ))
}

fn get_suppress(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(receiver(this).suppress_context.get())
}

fn set_suppress(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "can't delete numeric/char attribute"));
    };
    if !value.is_bool() {
        return Err(rt.raise(Exc::TypeError, "attribute value type must be bool"));
    }
    receiver(this).suppress_context.set_immediate(value);
    Ok(())
}

fn required(rt: &mut Rt, value: Option<Value>, name: &str) -> PyResult<Value> {
    value.ok_or_else(|| rt.raise(Exc::TypeError, format_args!("{name} may not be deleted")))
}

fn reject_keywords(rt: &mut Rt, this: Value, kwnames: Value) -> PyResult<()> {
    if keyword_count(kwnames) != 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("{}() takes no keyword arguments", rt.type_name(this)),
        ));
    }
    Ok(())
}

fn keyword_count(kwnames: Value) -> usize {
    Gc::<Tuple>::downcast(kwnames).map_or(0, tuple::len)
}

fn positional_count(args: &[Value], kwnames: Value) -> usize {
    args.len() - keyword_count(kwnames)
}

const fn small_int(value: i64) -> Value {
    Value::int(value).expect("small constant fits immediate range")
}

fn item(rt: &mut Rt, sequence: Value, index: usize) -> PyResult<Value> {
    let index = int::from_i64(rt, index as i64)?;
    if let Some(tuple) = Gc::<Tuple>::downcast(sequence) {
        return tuple::getitem(rt, tuple, index);
    }
    container::getitem(rt, sequence, index)
}

fn with_values<R>(rt: &mut Rt, count: usize, body: impl FnOnce(&mut Rt, &mut [Value]) -> R) -> R {
    let mut values = vec![Value::NONE; count];
    let mut roots = RootRange::new(values.as_ptr(), values.len());
    // SAFETY: values never resizes and roots stays at this address until unlinked below.
    unsafe { rt.th.link_roots(&raw mut roots) };
    let result = body(rt, &mut values);
    // SAFETY: linked above; no path returns before this unlink.
    unsafe { rt.th.unlink_roots(&raw mut roots) };
    result
}

fn iterable_tuple(rt: &mut Rt, iterable: Value) -> PyResult<Value> {
    if iterable.is_tuple() {
        return Ok(iterable);
    }
    let collected = list::from_slice(rt, &[])?;
    let collected_list = Gc::<List>::downcast(collected).expect("new list");
    list::extend(rt, collected_list, iterable)?;
    with_values(rt, list::len(collected_list), |rt, values| {
        for (index, slot) in values.iter_mut().enumerate() {
            *slot = item(rt, collected, index)?;
        }
        tuple::from_slice(rt, values)
    })
}

fn push_text(output: &mut Vec<u32>, text: &str) {
    output.extend(text.chars().map(u32::from));
}

fn push_value(output: &mut Vec<u32>, value: Value) {
    let text = Gc::<Str>::downcast(value).expect("text operation returned str");
    output.extend(string::code_points(text));
}

static BASE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(base_new)),
    MethodDef::method("__init__", NativeFn::Keywords(base_init)),
    MethodDef::method("__str__", NativeFn::NoArgs(base_str)),
    MethodDef::method("__repr__", NativeFn::NoArgs(base_repr)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(pickle::base_reduce)),
    MethodDef::method("__setstate__", NativeFn::OneArg(pickle::setstate)),
    MethodDef::method("with_traceback", NativeFn::OneArg(with_traceback)),
    MethodDef::method("add_note", NativeFn::OneArg(add_note)),
    MethodDef::getset("args", get_args, set_args),
    MethodDef::getset("__dict__", get_dict, set_dict),
    MethodDef::getset("__traceback__", get_traceback, set_traceback),
    MethodDef::getset("__cause__", get_cause, set_cause),
    MethodDef::getset("__context__", get_context, set_context),
    MethodDef::getset("__suppress_context__", get_suppress, set_suppress),
];

static KEY_METHODS: &[MethodDef] = &[MethodDef::method("__str__", NativeFn::NoArgs(key_str))];
