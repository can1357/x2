//! Immutable exception trees and their structure-preserving partitions.

use abi::Value;

use crate::attribute;
use crate::call;
use crate::error::{Exc, PyResult, Raised};
use crate::layout::Gc;
use crate::list::{self, List};
use crate::mro;
use crate::names::{Name, Slot};
use crate::number;
use crate::registry::BuiltinType;
use crate::repr;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{MethodDef, NativeFn, Type, TypeFlags};

use super::{
    Exception, allocate, base_init, constructors, is_subtype, item, iterable_tuple,
    positional_count, push_text, push_value, receiver, with_values,
};

pub(super) fn new(rt: &mut Rt, class: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let mut class = constructors::check_class(rt, class, BuiltinType::BaseExceptionGroup)?;
    let count = positional_count(args, kwnames);
    if count != 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("BaseExceptionGroup.__new__() takes exactly 2 arguments ({count} given)"),
        ));
    }
    let message = args[0];
    if Gc::<Str>::downcast(message).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "BaseExceptionGroup.__new__() argument 1 must be str, not {}",
                rt.arg_type_name(message)
            ),
        ));
    }
    let sequence = args[1];
    let sequence_type = rt.type_of(sequence);
    if sequence_type.slot(Slot::GetItem).is_none()
        || sequence_type.has_flags(TypeFlags::DICT_SUBCLASS)
    {
        return Err(rt.raise(
            Exc::TypeError,
            "second argument (exceptions) must be a sequence",
        ));
    }
    let exceptions = iterable_tuple(rt, sequence)?;
    let tuple = Gc::<Tuple>::downcast(exceptions).expect("tuple conversion");
    let count = tuple::len(tuple);
    if count == 0 {
        return Err(rt.raise(
            Exc::ValueError,
            "second argument (exceptions) must be a non-empty sequence",
        ));
    }
    let mut all_exceptions = true;
    for index in 0..count {
        let exception = item(rt, exceptions, index)?;
        if Gc::<Exception>::downcast(exception).is_none() {
            return Err(rt.raise(
                Exc::ValueError,
                format_args!("Item {index} of second argument (exceptions) is not an exception"),
            ));
        }
        all_exceptions &= is_subtype(rt, rt.type_of(exception), BuiltinType::Exception);
    }
    if class == rt.ty(BuiltinType::BaseExceptionGroup) && all_exceptions {
        class = rt.ty(BuiltinType::ExceptionGroup);
    } else if !all_exceptions && is_subtype(rt, class, BuiltinType::Exception) {
        if class == rt.ty(BuiltinType::ExceptionGroup) {
            return Err(rt.raise(
                Exc::TypeError,
                "Cannot nest BaseExceptions in an ExceptionGroup",
            ));
        }
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("Cannot nest BaseExceptions in '{}'", class.display_name()),
        ));
    }
    let args_tuple = tuple::from_slice(rt, &args[..2])?;
    let instance = allocate(rt, class, args_tuple)?;
    instance.detail(0).set(rt, instance, message);
    instance.detail(1).set(rt, instance, exceptions);
    // CPython keeps the repr of a custom sequence, which may change later.
    if !rt.has_type_flags(sequence, TypeFlags::LIST_SUBCLASS)
        && !rt.has_type_flags(sequence, TypeFlags::TUPLE_SUBCLASS)
    {
        let saved = repr::repr(rt, sequence)?;
        instance.detail(2).set(rt, instance, saved);
    }
    Ok(instance.value(rt))
}

/// `BaseExceptionGroup.__repr__`: `Name(message, exceptions)` from `self.exceptions`, shown
/// as a list when `args[1]` is one, or the saved repr of a custom sequence (CPython 3.15).
fn group_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let instance = receiver(this);
    let message = repr::repr(rt, instance.detail(0).get())?;
    let saved = instance.detail(2).get();
    let exceptions = if saved.is_unbound() {
        let args = Gc::<Tuple>::downcast(instance.args.get()).expect("args is always a tuple");
        let exceptions = instance.detail(1).get();
        let as_list = tuple::len(args) == 2
            && rt.has_type_flags(tuple::item(args, 1), TypeFlags::LIST_SUBCLASS);
        let shown = if as_list {
            let items = Gc::<Tuple>::downcast(exceptions).expect("group exceptions tuple");
            let items = tuple::as_slice(&items).to_vec();
            list::from_slice(rt, &items)?
        } else {
            exceptions
        };
        repr::repr(rt, shown)?
    } else {
        saved
    };
    let mut text = Vec::new();
    push_text(&mut text, &rt.type_name(this).to_string());
    text.push(u32::from(b'('));
    push_value(&mut text, message);
    push_text(&mut text, ", ");
    push_value(&mut text, exceptions);
    text.push(u32::from(b')'));
    string::from_code_points(rt, &text)
}

fn group_str(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let instance = receiver(this);
    let exceptions =
        Gc::<Tuple>::downcast(instance.detail(1).get()).expect("group exceptions tuple");
    let count = tuple::len(exceptions);
    let mut text = Vec::new();
    push_value(&mut text, instance.detail(0).get());
    let plural = if count == 1 { "" } else { "s" };
    push_text(&mut text, &format!(" ({count} sub-exception{plural})"));
    string::from_code_points(rt, &text)
}

fn get_message(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(receiver(this).detail(0).get())
}

fn get_exceptions(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(receiver(this).detail(1).get())
}

fn derive(rt: &mut Rt, this: Value, exceptions: Value) -> PyResult<Value> {
    let message = receiver(this).detail(0).get();
    let class = rt.ty(BuiltinType::BaseExceptionGroup).value(rt);
    new(rt, class, &[message, exceptions], Value::NONE)
}

#[derive(Clone, Copy)]
enum Matcher {
    Type(Gc<Type>),
    Tuple(Value),
    Predicate(Value),
}

impl Matcher {
    fn parse(rt: &mut Rt, value: Value) -> PyResult<Self> {
        if let Some(class) = Gc::<Type>::downcast(value) {
            if class.has_flags(TypeFlags::BASE_EXC_SUBCLASS) {
                return Ok(Self::Type(class));
            }
        } else if let Some(types) = Gc::<Tuple>::downcast(value) {
            for index in 0..tuple::len(types) {
                let item = item(rt, value, index)?;
                if !Gc::<Type>::downcast(item)
                    .is_some_and(|class| class.has_flags(TypeFlags::BASE_EXC_SUBCLASS))
                {
                    return Err(invalid_matcher(rt));
                }
            }
            return Ok(Self::Tuple(value));
        } else if rt.type_of(value).slot(Slot::Call).is_some() {
            return Ok(Self::Predicate(value));
        }
        Err(invalid_matcher(rt))
    }

    fn matches(self, rt: &mut Rt, exception: Value) -> PyResult<bool> {
        match self {
            Self::Type(class) => Ok(mro::is_subtype(rt.type_of(exception), class)),
            Self::Tuple(types) => {
                let count = tuple::len(Gc::<Tuple>::downcast(types).expect("matcher tuple"));
                for index in 0..count {
                    let class = item(rt, types, index)?;
                    let class = Gc::<Type>::downcast(class).expect("validated matcher class");
                    if mro::is_subtype(rt.type_of(exception), class) {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Self::Predicate(predicate) => {
                let result = call::call(rt, predicate, &[exception], Value::NONE)?;
                number::truthy(rt, result)
            }
        }
    }
}

fn invalid_matcher(rt: &mut Rt) -> Raised {
    rt.raise(Exc::TypeError,
        "expected an exception type, a tuple of exception types, or a callable (other than a class)")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Partition {
    Matched,
    Both,
}

fn subgroup(rt: &mut Rt, this: Value, matcher: Value) -> PyResult<Value> {
    let matcher = Matcher::parse(rt, matcher)?;
    partition(rt, this, matcher, Partition::Matched).map(|(matched, _)| matched)
}

fn split(rt: &mut Rt, this: Value, matcher: Value) -> PyResult<Value> {
    let matcher = Matcher::parse(rt, matcher)?;
    let (matched, rest) = partition(rt, this, matcher, Partition::Both)?;
    tuple::from_slice(rt, &[matched, rest])
}

fn partition(
    rt: &mut Rt,
    exception: Value,
    matcher: Matcher,
    mode: Partition,
) -> PyResult<(Value, Value)> {
    rt.check_native_stack(" in exceptiongroup_split")?;
    if matcher.matches(rt, exception)? {
        return Ok((exception, Value::NONE));
    }
    if !is_subtype(rt, rt.type_of(exception), BuiltinType::BaseExceptionGroup) {
        return Ok((Value::NONE, exception));
    }
    let instance = receiver(exception);
    let children = instance.detail(1).get();
    let count = tuple::len(Gc::<Tuple>::downcast(children).expect("immutable group exceptions"));
    with_values(rt, count * 2, |rt, values| {
        let mut matched_count = 0;
        let mut rest_count = 0;
        for index in 0..count {
            let child = item(rt, children, index)?;
            let (matched, rest) = partition(rt, child, matcher, mode)?;
            if !matched.is_none() {
                values[matched_count] = matched;
                matched_count += 1;
            }
            if mode == Partition::Both && !rest.is_none() {
                values[count + rest_count] = rest;
                rest_count += 1;
            }
        }
        let matched = derived_part(rt, exception, &values[..matched_count])?;
        let rest = if mode == Partition::Both {
            derived_part(rt, exception, &values[count..count + rest_count])?
        } else {
            Value::NONE
        };
        Ok((matched, rest))
    })
}

fn derived_part(rt: &mut Rt, original: Value, children: &[Value]) -> PyResult<Value> {
    if children.is_empty() {
        return Ok(Value::NONE);
    }
    let children = list::from_slice(rt, children)?;
    let derive_name = string::from_str(rt, "derive")?;
    let method = attribute::getattr(rt, original, derive_name)?;
    let derived = call::call(rt, method, &[children], Value::NONE)?;
    if !is_subtype(rt, rt.type_of(derived), BuiltinType::BaseExceptionGroup) {
        return Err(rt.raise(
            Exc::TypeError,
            "derive must return an instance of BaseExceptionGroup",
        ));
    }
    let source = receiver(original);
    let target = receiver(derived);
    target.traceback.set(rt, target, source.traceback.get());
    target.cause.set(rt, target, source.cause.get());
    target.context.set(rt, target, source.context.get());
    // Copying a cause (even None) sets suppression, matching CPython's chain setters.
    target.suppress_context.set_immediate(Value::TRUE);
    let notes_name = rt.name(Name::Notes);
    if let Some(notes) = attribute::getattr_opt(rt, original, notes_name)?
        && rt.type_of(notes).slot(Slot::GetItem).is_some()
        && !rt.type_of(notes).has_flags(TypeFlags::DICT_SUBCLASS)
    {
        let copy = list::from_slice(rt, &[])?;
        let copy_list = Gc::<List>::downcast(copy).expect("new list");
        list::extend(rt, copy_list, notes)?;
        attribute::setattr(rt, derived, notes_name, copy)?;
    }
    Ok(derived)
}

pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method("__init__", NativeFn::Keywords(base_init)),
    MethodDef::method("__str__", NativeFn::NoArgs(group_str)),
    MethodDef::method("__repr__", NativeFn::NoArgs(group_repr)),
    MethodDef::method("derive", NativeFn::OneArg(derive)),
    MethodDef::method("subgroup", NativeFn::OneArg(subgroup)),
    MethodDef::method("split", NativeFn::OneArg(split)),
    MethodDef::getter("message", get_message).as_member(),
    MethodDef::getter("exceptions", get_exceptions).as_member(),
];
