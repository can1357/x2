//! Ordinary exception allocators and explicit `__new__` safety checks.

use abi::Value;

use crate::error::{Exc, PyResult};
use crate::layout::Gc;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::tuple;
use crate::typeobj::{MethodDef, NativeFn, Type};

use super::{allocate, is_subtype, positional_count};

pub(super) fn check_class(rt: &mut Rt, class: Value, owner: BuiltinType) -> PyResult<Gc<Type>> {
    let Some(class) = Gc::<Type>::downcast(class) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{}.__new__(): argument 1 must be a type, not {}",
                owner.spec().name,
                rt.type_name(class)
            ),
        ));
    };
    if !is_subtype(rt, class, owner) {
        let name = class.display_name();
        let owner = owner.spec().name;
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("{owner}.__new__({name}): {name} is not a subtype of {owner}"),
        ));
    }
    Ok(class)
}

pub(super) fn new_for_type(
    rt: &mut Rt,
    class: Value,
    args: &[Value],
    kwnames: Value,
    owner: BuiltinType,
) -> PyResult<Value> {
    let class = check_class(rt, class, owner)?;
    for specialized in [BuiltinType::OSError, BuiltinType::BaseExceptionGroup] {
        if is_subtype(rt, class, specialized) {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "{}.__new__({}) is not safe, use {}.__new__()",
                    owner.spec().name,
                    class.display_name(),
                    specialized.spec().name
                ),
            ));
        }
    }
    let count = positional_count(args, kwnames);
    let args = tuple::from_slice(rt, &args[..count])?;
    allocate(rt, class, args).map(|instance| instance.value(rt))
}

macro_rules! ordinary_constructors {
    ($($id:ident => $function:ident,)*) => {
        $(
            fn $function(rt: &mut Rt, class: Value, args: &[Value], kw: Value) -> PyResult<Value> {
                new_for_type(rt, class, args, kw, BuiltinType::$id)
            }
        )*

        pub(super) const fn methods(id: BuiltinType) -> &'static [MethodDef] {
            match id {
                $(BuiltinType::$id => const { &[MethodDef::new(NativeFn::Keywords($function))] },)*
                _ => &[],
            }
        }
    };
}

ordinary_constructors! {
    Exception => exception_new,
    GeneratorExit => generator_exit_new,
    KeyboardInterrupt => keyboard_interrupt_new,
    ArithmeticError => arithmetic_new,
    FloatingPointError => floating_point_new,
    OverflowError => overflow_new,
    ZeroDivisionError => zero_division_new,
    AssertionError => assertion_new,
    BufferError => buffer_new,
    EOFError => eof_new,
    LookupError => lookup_new,
    IndexError => index_new,
    MemoryError => memory_new,
    ReferenceError => reference_new,
    RuntimeError => runtime_new,
    NotImplementedError => not_implemented_new,
    PythonFinalizationError => finalization_new,
    RecursionError => recursion_new,
    StopAsyncIteration => stop_async_new,
    SystemError => system_new,
    TypeError => type_error_new,
    ValueError => value_error_new,
    UnicodeError => unicode_new,
    Warning => warning_new,
    BytesWarning => bytes_warning_new,
    DeprecationWarning => deprecation_warning_new,
    EncodingWarning => encoding_warning_new,
    FutureWarning => future_warning_new,
    ImportWarning => import_warning_new,
    PendingDeprecationWarning => pending_warning_new,
    ResourceWarning => resource_warning_new,
    RuntimeWarning => runtime_warning_new,
    SyntaxWarning => syntax_warning_new,
    UnicodeWarning => unicode_warning_new,
    UserWarning => user_warning_new,
}
