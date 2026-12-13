//! Native containers and descriptors used by Python's unchanged `collections` module,
//! including the C `OrderedDict` that `collections/__init__.py` imports from here.

use abi::Value;
use objects::{
    BuiltinType, Exc, Fields, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, Type, attribute, call,
    container, dict, instance, int, intern, number, tuple,
};
use vm::{TypeKey, VmThread};

mod defaultdict;
mod deque;
mod odict;
mod tuplegetter;

/// Registry identity of `collections.deque`.
pub static DEQUE: TypeKey = TypeKey::new("collections.deque");
/// Registry identity of `collections.defaultdict`.
pub static DEFAULTDICT: TypeKey = TypeKey::new("collections.defaultdict");
/// Registry identity of the namedtuple field descriptor.
pub static TUPLEGETTER: TypeKey = TypeKey::new("collections._tuplegetter");
/// Registry identity of the forward deque iterator.
pub static DEQUE_ITERATOR: TypeKey = TypeKey::new("collections._deque_iterator");
/// Registry identity of the reverse deque iterator.
pub static DEQUE_REVERSE_ITERATOR: TypeKey = TypeKey::new("collections._deque_reverse_iterator");
/// Registry identity of `collections.OrderedDict`.
pub static ORDERED_DICT: TypeKey = TypeKey::new("collections.OrderedDict");
/// Registry identity of `odict_keys`, the keys view of an `OrderedDict`.
pub static ODICT_KEYS: TypeKey = TypeKey::new("collections.odict_keys");
/// Registry identity of `odict_values`, the values view of an `OrderedDict`.
pub static ODICT_VALUES: TypeKey = TypeKey::new("collections.odict_values");
/// Registry identity of `odict_items`, the items view of an `OrderedDict`.
pub static ODICT_ITEMS: TypeKey = TypeKey::new("collections.odict_items");
/// Registry identity of `odict_iterator`.
pub static ODICT_ITERATOR: TypeKey = TypeKey::new("collections.odict_iterator");

/// `deque.append(value)` on an exact `collections.deque`, without a method call (asyncio's
/// ready queue).
pub fn deque_append(rt: &mut Rt, this: Value, value: Value) -> PyResult<()> {
    deque::append_value(rt, this, value)
}

/// `len(deque)` of an exact `collections.deque`.
pub fn deque_len(rt: &Rt, this: Value) -> usize {
    deque::length(rt, this)
}

/// `deque.popleft()` on an exact `collections.deque`, without a method call.
pub fn deque_popleft(rt: &mut Rt, this: Value) -> PyResult<Value> {
    deque::popleft(rt, this)
}

/// `deque.clear()` on an exact `collections.deque`, without a method call.
pub fn deque_clear(rt: &mut Rt, this: Value) -> PyResult<()> {
    deque::clear(rt, this).map(drop)
}

/// Creates `_collections`; the importer invokes this lazily.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_collections")?;
    deque::install(vm, module)?;
    defaultdict::install(vm, module)?;
    odict::install(vm, module)?;
    tuplegetter::install(vm, module)?;
    crate::module::native(&mut vm.rt, module, &COUNT_ELEMENTS)?;
    let doc = objects::string::from_str(
        &mut vm.rt,
        "High performance data structures.\n- deque:        ordered collection accessible from endpoints only\n- defaultdict:  dict subclass with a default value factory\n",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    Ok(module)
}

/// The native fields of `this`, found once by an operation that uses several.
fn fields(rt: &Rt, this: Value) -> Fields {
    rt.fields(this).expect("native collections fields")
}

fn field(rt: &Rt, this: Value, index: usize) -> Value {
    fields(rt, this).get(index)
}

fn set(rt: &Rt, this: Value, index: usize, value: Value) {
    fields(rt, this).set(rt, index, value);
}

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    // SAFETY: native builtins always receive the runtime embedded in a VmThread.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(key)
        .expect("_collections initialized")
}

fn new_instance(rt: &mut Rt, class: Value) -> PyResult<Value> {
    instance::new(rt, Gc::<Type>::downcast(class).expect("__new__ class"))
}

fn ssize(rt: &mut Rt, value: Value) -> PyResult<isize> {
    let index = number::index(rt, value)?;
    int::to_i64(index)
        .map(|index| index as isize)
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C ssize_t",
            )
        })
}

fn alias(rt: &mut Rt, class: Value, argument: Value) -> PyResult<Value> {
    crate::generics::alias(rt, class, argument)
}

fn state(rt: &mut Rt, this: Value) -> PyResult<Value> {
    instance::getstate(rt, this)
}

fn type_name(rt: &Rt, this: Value) -> Gc<objects::string::Str> {
    let ty = rt.type_of(this);
    let value = if ty.has_flags(objects::TypeFlags::HEAP_TYPE) {
        ty.name.get()
    } else {
        ty.qualname.get()
    };
    Gc::<objects::string::Str>::downcast(value).expect("type name")
}

fn repr_start(name: Gc<objects::string::Str>, contents: usize) -> Vec<u32> {
    let mut output = Vec::with_capacity(objects::string::len(name) + contents + 2);
    output.extend(objects::string::code_points(name));
    output.push(u32::from('('));
    output
}

fn append_text(output: &mut Vec<u32>, text: Gc<objects::string::Str>) {
    output.extend(objects::string::code_points(text));
}

fn base_call(
    rt: &mut Rt,
    base: BuiltinType,
    slot: Slot,
    this: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let method = rt.ty(base).slot(slot).expect("base slot installed");
    call::call_method_value(rt, method, this, args, names)
}

static COUNT_ELEMENTS: MethodDef = MethodDef::method(
    "_count_elements",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: count_elements,
    },
);

fn count_elements(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let mapping = args[0];
    let iterator = container::iter(rt, args[1])?;
    let name = intern::intern_static(rt, "get")?;
    let key = Gc::<objects::string::Str>::downcast(name).expect("interned name");
    let base = rt.ty(BuiltinType::Dict);
    let ty = rt.type_of(mapping);
    let native_get = objects::mro::lookup(ty, key) == objects::mro::lookup(base, key);
    let native_set = ty.slot(Slot::SetItem) == base.slot(Slot::SetItem);
    let one = Value::int(1).expect("one");
    if let Some(mapping) = Gc::<dict::Dict>::downcast(mapping).filter(|_| native_get && native_set)
    {
        while let Some(key) = container::next(rt, iterator)? {
            if let Some(done) = dict::increment_counter(rt, mapping, key) {
                done?;
                continue;
            }
            let hash = objects::hashing::hash(rt, key)?;
            let count = match dict::lookup_known_hash(rt, mapping, key, hash)? {
                None => one,
                Some(count) => number::binary_op(rt, objects::BinOp::Add, count, one)?,
            };
            dict::setitem_known_hash(rt, mapping, key, count, hash)?;
        }
    } else {
        let get = attribute::getattr(rt, mapping, name)?;
        let zero = Value::int(0).expect("zero");
        while let Some(key) = container::next(rt, iterator)? {
            let count = call::call(rt, get, &[key, zero], Value::NONE)?;
            let count = if count == zero {
                one
            } else {
                number::binary_op(rt, objects::BinOp::Add, count, one)?
            };
            container::setitem(rt, mapping, key, count)?;
        }
    }
    Ok(Value::NONE)
}
