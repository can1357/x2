//! CPython 3.14's lazy iterator algebra.
//!
//! Iterator state is stored in traced, barriered instance fields. In particular,
//! tee buffers are linked chunks, so fast consumers do not retain old chunks.

use abi::Value;
use objects::runtime::try_rooted;
use objects::tuple::{self, Tuple};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BinOp, BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, RichOp, Rt, Slot,
    Type, TypeFlags, call, compare, container, instance, int, list, mro, number, repr, string,
};
use vm::{TypeKey, VmThread};
use vm::dunder::iter_rows::REPEAT_TYPE;

mod arguments;
mod combinatorics;
mod documentation;
mod grouping;
mod streams;
use arguments::*;
use combinatorics::*;
use grouping::*;
use streams::*;

macro_rules! keys {
    ($($key:ident => $name:literal),* $(,)?) => {$ (
        #[doc = concat!("Registry identity for `itertools.", $name, "`.")]
        pub static $key: TypeKey = TypeKey::new(concat!("itertools.", $name));
    )*};
}
keys! {
    ACCUMULATE_TYPE => "accumulate", BATCHED_TYPE => "batched",
    CHAIN_TYPE => "chain", COMBINATIONS_TYPE => "combinations",
    CWR_TYPE => "combinations_with_replacement", COMPRESS_TYPE => "compress",
    COUNT_TYPE => "count", CYCLE_TYPE => "cycle", DROPWHILE_TYPE => "dropwhile",
    FILTERFALSE_TYPE => "filterfalse", GROUPBY_TYPE => "groupby",
    GROUPER_TYPE => "_grouper", ISLICE_TYPE => "islice", PAIRWISE_TYPE => "pairwise",
    PERMUTATIONS_TYPE => "permutations", PRODUCT_TYPE => "product",
    STARMAP_TYPE => "starmap", TAKEWHILE_TYPE => "takewhile",
    TEE_TYPE => "_tee", TEE_DATA_TYPE => "_tee_dataobject", ZIP_LONGEST_TYPE => "zip_longest",
}

const S: usize = 0;
const A: usize = 1;
const B: usize = 2;
const C: usize = 3;
const D: usize = 4;
const E: usize = 5;

/// Creates the fully populated native `itertools` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "itertools")?;
    for (key, name, fields, methods) in [
        (&ACCUMULATE_TYPE, "accumulate", 4, ACCUMULATE_METHODS),
        (&BATCHED_TYPE, "batched", 3, BATCHED_METHODS),
        (&CHAIN_TYPE, "chain", 2, CHAIN_METHODS),
        (&COMBINATIONS_TYPE, "combinations", 5, COMBINATIONS_METHODS),
        (&CWR_TYPE, "combinations_with_replacement", 5, CWR_METHODS),
        (&COMPRESS_TYPE, "compress", 2, COMPRESS_METHODS),
        (&COUNT_TYPE, "count", 3, COUNT_METHODS),
        (&CYCLE_TYPE, "cycle", 3, CYCLE_METHODS),
        (&DROPWHILE_TYPE, "dropwhile", 3, DROPWHILE_METHODS),
        (&FILTERFALSE_TYPE, "filterfalse", 2, FILTERFALSE_METHODS),
        (&GROUPBY_TYPE, "groupby", 6, GROUPBY_METHODS),
        (&GROUPER_TYPE, "_grouper", 2, GROUPER_METHODS),
        (&ISLICE_TYPE, "islice", 5, ISLICE_METHODS),
        (&PAIRWISE_TYPE, "pairwise", 2, PAIRWISE_METHODS),
        (&PERMUTATIONS_TYPE, "permutations", 6, PERMUTATIONS_METHODS),
        (&PRODUCT_TYPE, "product", 4, PRODUCT_METHODS),
        (&REPEAT_TYPE, "repeat", 2, REPEAT_METHODS),
        (&STARMAP_TYPE, "starmap", 2, STARMAP_METHODS),
        (&TAKEWHILE_TYPE, "takewhile", 3, TAKEWHILE_METHODS),
        (&TEE_TYPE, "_tee", 2, TEE_METHODS),
        (&TEE_DATA_TYPE, "_tee_dataobject", 4, TEE_DATA_METHODS),
        (&ZIP_LONGEST_TYPE, "zip_longest", 3, ZIP_LONGEST_METHODS),
    ] {
        let flags = if core::ptr::eq(key, &TEE_TYPE) {
            TypeFlags::SUPPORTS_WEAKREF
        } else if core::ptr::eq(key, &TEE_DATA_TYPE) || core::ptr::eq(key, &GROUPER_TYPE) {
            TypeFlags::NONE
        } else {
            TypeFlags::BASE_TYPE
        };
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name,
                module: "itertools",
                doc: documentation::doc(name),
                layout: instance::layout(fields),
                flags,
                methods,
            },
            &[],
        )?;
        if core::ptr::eq(key, &REPEAT_TYPE) {
            ty.iternext.set(Some(repeat_step));
        }
        vm.register_type(key, ty);
        crate::module::add(vm, module, name, ty.value(&vm.rt))?;
    }
    crate::module::native(&mut vm.rt, module, &TEE_FUNCTION)?;
    let doc = string::from_str(&mut vm.rt, documentation::MODULE)?;
    crate::module::add(vm, module, "__doc__", doc)?;
    Ok(module)
}

fn field(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this).expect("itertools instance").get(index)
}

fn set(rt: &Rt, this: Value, index: usize, value: Value) {
    rt.fields(this)
        .expect("itertools instance")
        .set(rt, index, value);
}

fn construct(rt: &mut Rt, class: Value, values: &[Value]) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("__new__ class");
    let result = instance::new(rt, class)?;
    for (index, &value) in values.iter().enumerate() {
        set(rt, result, index, value);
    }
    Ok(result)
}

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    // SAFETY: native itertools methods are installed only on VmThread runtimes.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(key)
        .expect("itertools initialized")
}

fn make(rt: &mut Rt, key: &'static TypeKey, values: &[Value]) -> PyResult<Value> {
    let ty = registered(rt, key).value(rt);
    construct(rt, ty, values)
}

fn stop(rt: &mut Rt) -> Raised {
    rt.raise(Exc::StopIteration, ErrArg::Empty)
}

fn next_raw(rt: &mut Rt, source: Value) -> PyResult<Value> {
    // Unlike `container::next`, retain a raised StopIteration and its arguments.
    if let Some(result) = container::next_builtin(rt, source) {
        return result?.ok_or_else(|| stop(rt));
    }
    let method = rt
        .type_of(source)
        .slot(Slot::Next)
        .expect("validated iterator");
    call::call_method_value(rt, method, source, &[], Value::NONE)
}

const fn iterator_self(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

fn integer(rt: &mut Rt, value: i64) -> PyResult<Value> {
    int::from_i64(rt, value)
}

fn index_field(rt: &Rt, this: Value, index: usize) -> i64 {
    int::to_i64(field(rt, this, index)).expect("machine-sized iterator index")
}

fn set_index(rt: &mut Rt, this: Value, index: usize, value: i64) -> PyResult<()> {
    let value = integer(rt, value)?;
    set(rt, this, index, value);
    Ok(())
}

fn as_list(value: Value) -> Gc<list::List> {
    Gc::downcast(value).expect("iterator's private list")
}

fn as_tuple(value: Value) -> Gc<Tuple> {
    Gc::downcast(value).expect("iterator's private tuple")
}

macro_rules! iterator_methods {
    ($new:ident, $next:ident $(, $extra:expr)* $(,)?) => {
        &[
            MethodDef::new(NativeFn::Keywords($new)),
            MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
            MethodDef::method("__next__", NativeFn::NoArgs($next)),
            $($extra,)*
        ]
    };
}
use iterator_methods;
