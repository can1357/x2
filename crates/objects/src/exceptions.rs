//! Builtin exceptions, lazy materialisation, chaining and exception groups.

mod constructors;
mod groups;
mod members;
mod pickle;
mod special;

use core::{ptr, slice};

use abi::{GcHeader, ObjKind, Value, rooted};
use gc::Tracer;

use crate::attribute;
use crate::call;
use crate::container;
use crate::descr;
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
use crate::typeobj::{InstanceLayout, MethodDef, MethodKind, NativeFn, SetterFn, Type};

/// Storage shared by all exception classes.
///
/// It is followed by the `detail` cells that
/// type-specific members use: as many as the nearest builtin exception class needs
/// ([`detail_count`]), recorded in the header's `aux` word (a count, no pointer).
#[repr(C)]
pub struct Exception {
    header: GcHeader,
    args: ValueCell,
    traceback: ValueCell,
    cause: ValueCell,
    context: ValueCell,
    suppress_context: ValueCell,
}

impl Exception {
    /// Number of `detail` cells after the struct.
    #[inline(always)]
    const fn detail_len(&self) -> usize {
        self.header.aux() as usize
    }

    /// The `detail` cells after the struct.
    #[inline(always)]
    const fn details(&self) -> &[ValueCell] {
        let start = ptr::from_ref(self)
            .cast::<u8>()
            .wrapping_add(size_of::<Self>())
            .cast::<ValueCell>();
        // SAFETY: `detail_len` cells follow the struct inside the object (`size`), all
        // initialised by `allocate` before the object is shared; cells are interior-mutable.
        unsafe { slice::from_raw_parts(start, self.detail_len()) }
    }

    /// Detail cell `index`; the members of a class only use indices its layout provides
    /// (descriptors check their receiver's type first).
    #[inline(always)]
    const fn detail(&self, index: usize) -> &ValueCell {
        &self.details()[index]
    }
}

// SAFETY: repr(C), header first, zero-valid cells (an all-zero `aux` means no detail cells);
// `size` covers the struct and the detail cells `allocate` writes; every edge is traced here.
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
        for cell in self.details() {
            tracer.value(cell.get());
        }
    }

    fn size(&self) -> usize {
        size_of::<Self>() + self.detail_len() * size_of::<ValueCell>()
    }
}

/// Detail cells of the instances of builtin exception `id` (CPython's extra struct members).
fn detail_count(id: BuiltinType) -> usize {
    const COUNTS: [(BuiltinType, usize); 11] = [
        (BuiltinType::SyntaxError, 9),
        (BuiltinType::OSError, 5),
        (BuiltinType::UnicodeEncodeError, 5),
        (BuiltinType::UnicodeDecodeError, 5),
        (BuiltinType::UnicodeTranslateError, 5),
        (BuiltinType::ImportError, 4),
        (BuiltinType::AttributeError, 2),
        (BuiltinType::BaseExceptionGroup, 3),
        (BuiltinType::StopIteration, 1),
        (BuiltinType::SystemExit, 1),
        (BuiltinType::NameError, 1),
    ];
    COUNTS
        .iter()
        .find(|&&(base, _)| builtin_subtype(id, base))
        .map_or(0, |&(_, count)| count)
}

/// Trailing fields inherited by every exception subclass. Native detail cells contribute
/// to `basic_size`, not to this count; field zero is the instance dictionary.
pub const BASE_FIELDS: u16 = 1;

/// Registers exception storage, builtin layouts and namespaces, and emergency `MemoryError`.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<Exception>();
    for &exc in Exc::ALL {
        let id = exc.builtin();
        rt.set_builtin_layout(
            id,
            InstanceLayout {
                kind: Some(ObjKind::Exception),
                fields: BASE_FIELDS,
                dict_field: 0,
                basic_size: (size_of::<Exception>() + detail_count(id) * size_of::<ValueCell>())
                    as u32,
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
    let empty = rt.shared.get_mut().consts.empty_tuple;
    let emergency = allocate(rt, class, empty)?;
    rt.shared.get_mut().consts.memory_error = emergency.value(rt);
    Ok(())
}

/// Constructs a lazy error without using builtin slot tables; emergency memory errors never allocate.
pub fn materialize(rt: &mut Rt, class: Gc<Type>, arg: ErrArg) -> PyResult<Value> {
    if class == rt.ty(BuiltinType::MemoryError) {
        return Ok(rt.shared.get_mut().consts.memory_error);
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
            rooted(rt, tuple::len(args_tuple), |rt, values| {
                for (index, slot) in values.cells().iter().enumerate() {
                    slot.set(item(rt, args, index)?);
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
    let details = class.layout().basic_size as usize - size_of::<Exception>();
    if details == 0 || class == rt.ty(BuiltinType::StopIteration) {
        // `BaseException.__init__` (or `StopIteration`'s, which also keeps the first argument
        // as `value`): the args tuple goes straight into the new instance.
        let args_tuple = tuple::from_slice(rt, args)?;
        let instance = allocate(rt, class, args_tuple)?;
        if details != 0 {
            let value = args.first().copied().unwrap_or(Value::NONE);
            instance.detail(0).set(rt, instance, value);
        }
        return Ok(instance.value(rt));
    }
    let empty = rt.shared.get_mut().consts.empty_tuple;
    let instance = allocate(rt, class, empty)?;
    special::initialize(rt, instance, args, Value::NONE)?;
    Ok(instance.value(rt))
}

fn allocate(rt: &mut Rt, class: Gc<Type>, args: Value) -> PyResult<Gc<Exception>> {
    let size = class.layout().basic_size as usize;
    let details = (size - size_of::<Exception>()) / size_of::<ValueCell>();
    // SAFETY: every cell of the struct and the detail count are written below before anything
    // can allocate, and the detail cells right after the count; until then only this local
    // refers to the object.
    let instance = unsafe { rt.alloc_uninit::<Exception>(class, size)? };
    // SAFETY: the header is live; nothing refers into `aux`; it holds a count, no pointer.
    unsafe { (*instance.header_ptr().as_ptr()).set_aux(details as u32) };
    instance.args.set(rt, instance, args);
    instance.traceback.set_immediate(Value::NONE);
    instance.cause.set_immediate(Value::NONE);
    instance.context.set_immediate(Value::NONE);
    instance.suppress_context.set_immediate(Value::FALSE);
    for cell in instance.details() {
        cell.set_immediate(Value::UNBOUND);
    }
    // `start` and `end` of the three `UnicodeError` subclasses with members; `UnicodeError`
    // itself has `BaseException`'s layout, so a class deriving from it may carry another
    // family's cells (`class X(AttributeError, UnicodeError)`).
    if details != 0
        && [
            BuiltinType::UnicodeEncodeError,
            BuiltinType::UnicodeDecodeError,
            BuiltinType::UnicodeTranslateError,
        ]
        .into_iter()
        .any(|base| is_subtype(rt, class, base))
    {
        instance.detail(2).set_immediate(small_int(0));
        instance.detail(3).set_immediate(small_int(0));
    }
    Ok(instance)
}

/// Reads and validates a `UnicodeDecodeError`'s native input after an error callback.
pub fn decode_error_object(rt: &mut Rt, error: Value) -> PyResult<Gc<crate::bytes::Bytes>> {
    if !is_subtype(rt, rt.type_of(error), BuiltinType::UnicodeDecodeError) {
        return Err(rt.raise(Exc::TypeError, "expected UnicodeDecodeError"));
    }
    let object = receiver(error).detail(1).get();
    if object.is_unbound() {
        return Err(rt.raise(Exc::TypeError, "UnicodeError 'object' attribute is not set"));
    }
    Gc::downcast(object).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            "UnicodeError 'object' attribute must be a bytes",
        )
    })
}

fn receiver(value: Value) -> Gc<Exception> {
    Gc::<Exception>::downcast(value).expect("exception descriptor checked its receiver")
}

fn is_subtype(rt: &Rt, class: Gc<Type>, base: BuiltinType) -> bool {
    match class.builtin.get() {
        Some(id) => builtin_subtype(id, base),
        // A class's MRO lists every builtin it derives from; builtin MROs do not exist before
        // `typeops::init`, which is why builtins use the table above instead.
        None => mro::is_subtype(class, rt.ty(base)),
    }
}

/// Words of a [`BuiltinType`] bit set.
const ANCESTOR_WORDS: usize = BuiltinType::COUNT.div_ceil(64);

/// For each builtin type, the set of builtin types it derives from (itself included), computed
/// from the static specs (bases precede their subclasses in `BuiltinType::ALL`).
static ANCESTORS: [[u64; ANCESTOR_WORDS]; BuiltinType::COUNT] = {
    let mut table = [[0_u64; ANCESTOR_WORDS]; BuiltinType::COUNT];
    let mut index = 0;
    while index < BuiltinType::COUNT {
        table[index][index / 64] |= 1 << (index % 64);
        let bases = BuiltinType::ALL[index].spec().bases;
        let mut base = 0;
        while base < bases.len() {
            let parent = bases[base] as usize;
            let mut word = 0;
            while word < ANCESTOR_WORDS {
                table[index][word] |= table[parent][word];
                word += 1;
            }
            base += 1;
        }
        index += 1;
    }
    table
};

/// `issubclass(id, base)` for two builtin types: one bit test.
#[inline]
fn builtin_subtype(id: BuiltinType, base: BuiltinType) -> bool {
    let base = base as usize;
    ANCESTORS[id as usize][base / 64] & (1 << (base % 64)) != 0
}

/// True when calling `init` (a class's `__init__`) on the exception `obj` just created by a
/// native `__new__` (`new`) with these arguments would change nothing observable:
/// `BaseException.__init__` with no keywords stores `args` as the args tuple, and `__new__`
/// already stored a tuple of exactly these objects, which has not escaped. `typeops::call_type`
/// then skips the call (CPython passes both methods the same args tuple).
pub(crate) fn init_is_redundant(
    obj: Value,
    init: Value,
    new: Value,
    args: &[Value],
    kwnames: Value,
) -> bool {
    if keyword_count(kwnames) != 0 {
        return false;
    }
    if !is_base_init(init) {
        return false;
    }
    if !descr::native_def(new).is_some_and(|def| matches!(def.kind, MethodKind::New(_))) {
        return false;
    }
    let Some(current) = Gc::<Exception>::downcast(obj)
        .and_then(|instance| Gc::<Tuple>::downcast(instance.args.get()))
    else {
        return false;
    };
    tuple::len(current) == args.len()
        && args
            .iter()
            .enumerate()
            .all(|(index, &arg)| tuple::item(current, index) == arg)
}

/// CPython's `set_attribute_error_context`: gives the `AttributeError` instance `exception`
/// its `name` and `obj` when neither is set yet, so tracebacks can suggest a near-miss name.
///
/// Anything else (another exception, an already augmented one) is left alone.
pub fn set_attribute_error_context(rt: &Rt, exception: Value, name: Value, obj: Value) {
    let Some(instance) = Gc::<Exception>::downcast(exception) else {
        return;
    };
    if !is_subtype(rt, instance.ty(), BuiltinType::AttributeError) || instance.detail_len() < 2 {
        return;
    }
    if !instance.detail(0).get().is_unbound() || !instance.detail(1).get().is_unbound() {
        return;
    }
    instance.detail(0).set(rt, instance, name);
    instance.detail(1).set(rt, instance, obj);
}

/// Whether `init` is `BaseException.__init__`: by name and owner, because the address of a
/// `MethodDef` in a `static` table is not an identity across crates or codegen units.
fn is_base_init(init: Value) -> bool {
    descr::native_def(init).is_some_and(|def| def.name == "__init__")
        && Gc::<descr::NativeFunction>::downcast(init)
            .and_then(|function| function.owner())
            .is_some_and(|owner| owner.builtin.get() == Some(BuiltinType::BaseException))
}

/// True when calling the class `ty` (whose `__new__` and `__init__` slots hold `new` and
/// `init`) only allocates an exception holding the positional arguments: `new` is an
/// ordinary builtin exception `__new__` of a base of `ty` and `init` is
/// `BaseException.__init__`, whose call `typeops::call_type` skips ([`init_is_redundant`]).
pub(crate) fn constructs_directly(rt: &Rt, ty: Gc<Type>, new: Value, init: Value) -> bool {
    is_base_init(init) && ordinary_new(rt, ty, new)
}

/// True when `new` is an ordinary builtin exception `__new__` (not `OSError`'s or an
/// exception group's) of a base of `ty`: calling it with `ty` only allocates an instance
/// holding the positional arguments.
fn ordinary_new(rt: &Rt, ty: Gc<Type>, new: Value) -> bool {
    let Some(owner) = Gc::<descr::NativeFunction>::downcast(new).and_then(|new| new.owner()) else {
        return false;
    };
    let Some(id) = owner.builtin.get() else {
        return false;
    };
    let ordinary = builtin_subtype(id, BuiltinType::BaseException)
        && !builtin_subtype(id, BuiltinType::OSError)
        && !builtin_subtype(id, BuiltinType::BaseExceptionGroup);
    ordinary
        && mro::is_subtype(ty, owner)
        && !is_subtype(rt, ty, BuiltinType::OSError)
        && !is_subtype(rt, ty, BuiltinType::BaseExceptionGroup)
}

/// True when `ty.__new__(ty, *args)` only allocates an exception instance holding `args`,
/// whatever its `__init__` does afterwards.
///
/// Such a class has its own initializer, like the JS `Error` classes. Never runs Python or
/// raises.
#[inline]
pub fn new_allocates(rt: &Rt, ty: Gc<Type>) -> bool {
    ty.slot(crate::names::Slot::New)
        .is_some_and(|new| ordinary_new(rt, ty, new))
}

/// True when calling the exception class `ty` only allocates an instance holding the
/// positional arguments.
///
/// That is [`constructs_directly`] on its own `__new__` and `__init__`: the call runs nothing and fails only for memory.
#[inline]
pub fn allocates_only(rt: &Rt, ty: Gc<Type>) -> bool {
    match (
        ty.slot(crate::names::Slot::New),
        ty.slot(crate::names::Slot::Init),
    ) {
        (Some(new), Some(init)) => constructs_directly(rt, ty, new, init),
        _ => false,
    }
}

/// `C(*args)` for an exception class [`allocates_only`] accepted, unchanged since (its version
/// guarded).
///
/// The instance whose `args` is the tuple of `args`, without checking the class again. For a
/// class only [`new_allocates`] accepted it is `C.__new__(C, *args)`: the caller runs the
/// initializer.
pub fn construct_allocating(rt: &mut Rt, ty: Gc<Type>, args: &[Value]) -> PyResult<Value> {
    construct_direct(rt, ty, args)
}

/// `C(*args)` for a class [`constructs_directly`] accepted: an instance whose `args` is the
/// tuple of `args`, exactly what `type.__call__` builds through `__new__`.
pub(crate) fn construct_direct(rt: &mut Rt, ty: Gc<Type>, args: &[Value]) -> PyResult<Value> {
    let args = tuple::from_slice(rt, args)?;
    allocate(rt, ty, args).map(|instance| instance.value(rt))
}

/// Stores the tuple of `args` as the `args` of `exception`, as `BaseException.__init__` does.
///
/// No `args` descriptor is looked up, and a current tuple holding exactly these values (the
/// same objects) is kept; `false`, nothing stored, when `exception` is no exception
/// instance. The caller roots `exception` and `args`.
///
/// # Errors
/// `MemoryError` when the tuple cannot be allocated.
pub fn store_args(rt: &mut Rt, exception: Value, args: &[Value]) -> PyResult<bool> {
    let Some(instance) = Gc::<Exception>::downcast(exception) else {
        return Ok(false);
    };
    if Gc::<Tuple>::exact(instance.args.get()).is_some_and(|current| tuple::as_slice(&current) == args) {
        return Ok(true);
    }
    let args = tuple::from_slice(rt, args)?;
    let instance = receiver(exception);
    instance.args.set(rt, instance, args);
    Ok(true)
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
        0 => Ok(rt.shared.get_mut().consts.empty_str),
        1 => {
            let arg = item(rt, args, 0)?;
            repr::to_str(rt, arg)
        }
        _ => repr::repr(rt, args),
    }
}

fn base_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let text = base_repr_points(rt, this)?;
    string::from_code_points(rt, &text)
}

/// `BaseException.__repr__` as code points: `Name(arg, …)`.
fn base_repr_points(rt: &mut Rt, this: Value) -> PyResult<Vec<u32>> {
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
    Ok(text)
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

/// Reads a chaining field of `exception` straight from the struct.
///
/// `exception.__traceback__`, `__cause__`, `__context__` or `__suppress_context__` read
/// straight from the struct, as CPython's C code reads them (what `BaseException`'s own
/// descriptors return, without a lookup); `None` when `exception` is no exception instance or
/// `name` is another name.
#[inline]
pub fn chain_field(exception: Value, name: Name) -> Option<Value> {
    let instance = Gc::<Exception>::downcast(exception)?;
    let cell = match name {
        Name::Traceback => &instance.traceback,
        Name::Cause => &instance.cause,
        Name::Context => &instance.context,
        Name::SuppressContext => &instance.suppress_context,
        _ => return None,
    };
    Some(cell.get())
}

/// Writes one of the fields of [`chain_field`].
///
/// Writes one of the fields of [`chain_field`] with the validation of `BaseException`'s
/// setters (setting `__cause__` also sets `__suppress_context__`); `None` (nothing done) when
/// `exception` is no exception instance or `name` is another name.
pub fn set_chain_field(
    rt: &mut Rt,
    exception: Value,
    name: Name,
    value: Value,
) -> Option<PyResult<()>> {
    Gc::<Exception>::downcast(exception)?;
    let setter: SetterFn = match name {
        Name::Traceback => set_traceback,
        Name::Cause => set_cause,
        Name::Context => set_context,
        Name::SuppressContext => set_suppress,
        _ => return None,
    };
    Some(setter(rt, exception, Some(value)))
}

fn get_traceback(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(receiver(this).traceback.get())
}

fn set_traceback(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let value = required(rt, value, "__traceback__")?;
    if !value.is_none()
        && !rt
            .shared()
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

fn iterable_tuple(rt: &mut Rt, iterable: Value) -> PyResult<Value> {
    if iterable.is_tuple() {
        return Ok(iterable);
    }
    let collected = list::from_slice(rt, &[])?;
    let collected_list = Gc::<List>::downcast(collected).expect("new list");
    list::extend(rt, collected_list, iterable)?;
    rooted(rt, list::len(collected_list), |rt, values| {
        for (index, slot) in values.cells().iter().enumerate() {
            slot.set(item(rt, collected, index)?);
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
    MethodDef::getset("__suppress_context__", get_suppress, set_suppress).as_member(),
];

static KEY_METHODS: &[MethodDef] = &[MethodDef::method("__str__", NativeFn::NoArgs(key_str))];
