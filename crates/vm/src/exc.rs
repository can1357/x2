//! Exception normalization, matching, exception-group recombination and context protocols.

use core::hint::cold_path;

use abi::{FUNC_SLOT, Value};
use objects::list::{self, List};
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, MethodDef, Name, NativeFn, PyResult, Raised, Rt, Slot, Type,
    TypeFlags, attribute, call, descr, intern, mro, repr, slots,
};

use crate::frame;
use crate::function::Function;
use crate::scratch::rooted;
use crate::state::VmThread;
use crate::traceback::{exception_field, format_exception, new_entry_at, set_exception_field};

#[derive(Clone, Copy)]
enum MatchKind {
    Ordinary,
    Star,
}

/// Matches an exception against a validated exception class or flat tuple of classes.
pub fn exception_matches(vm: &mut VmThread, exception: Value, class: Value) -> PyResult<bool> {
    validate_target(&mut vm.rt, class, MatchKind::Ordinary)?;
    Ok(matches_target(&vm.rt, exception, class))
}

/// [`exception_matches`] without the error: `None` when a member of `target` is no exception
/// class (the caller then raises through [`exception_matches`]). Reads only, calls nothing
/// out of line: the fast `EXC_MATCH` answers with it.
#[inline(always)]
pub(crate) fn matches_quick(rt: &Rt, exception: Value, target: Value) -> Option<bool> {
    let class = |value: Value| {
        Gc::<Type>::downcast(value).filter(|class| class.has_flags(TypeFlags::BASE_EXC_SUBCLASS))
    };
    let ty = rt.type_of(exception);
    if let Some(classes) = Gc::<Tuple>::downcast(target) {
        // Every member is validated before the answer, as `validate_target` does.
        let mut found = false;
        for &member in tuple::as_slice(&classes) {
            found |= mro::is_subtype(ty, class(member)?);
        }
        Some(found)
    } else {
        Some(mro::is_subtype(ty, class(target)?))
    }
}

fn validate_target(rt: &mut Rt, target: Value, kind: MatchKind) -> PyResult<()> {
    // CPython validates every member as an exception class before checking the
    // except-star prohibition, even when an earlier member is a group class.
    validate_members(rt, target, MatchKind::Ordinary)?;
    if matches!(kind, MatchKind::Star) {
        validate_members(rt, target, MatchKind::Star)?;
    }
    Ok(())
}

fn validate_members(rt: &mut Rt, target: Value, kind: MatchKind) -> PyResult<()> {
    if let Some(classes) = Gc::<Tuple>::downcast(target) {
        for index in 0..tuple::len(classes) {
            validate_class(rt, tuple::item(classes, index), kind)?;
        }
        Ok(())
    } else {
        validate_class(rt, target, kind)
    }
}

fn validate_class(rt: &mut Rt, value: Value, kind: MatchKind) -> PyResult<()> {
    let Some(class) =
        Gc::<Type>::downcast(value).filter(|class| class.has_flags(TypeFlags::BASE_EXC_SUBCLASS))
    else {
        return Err(rt.raise(
            Exc::TypeError,
            "catching classes that do not inherit from BaseException is not allowed",
        ));
    };
    if matches!(kind, MatchKind::Star)
        && mro::is_subtype(class, rt.ty(BuiltinType::BaseExceptionGroup))
    {
        return Err(rt.raise(
            Exc::TypeError,
            "catching ExceptionGroup with except* is not allowed. Use except instead.",
        ));
    }
    Ok(())
}

fn matches_target(rt: &Rt, exception: Value, target: Value) -> bool {
    let ty = rt.type_of(exception);
    if let Some(classes) = Gc::<Tuple>::downcast(target) {
        (0..tuple::len(classes)).any(|index| {
            let class = Gc::<Type>::downcast(tuple::item(classes, index))
                .expect("validated exception class");
            mro::is_subtype(ty, class)
        })
    } else {
        mro::is_subtype(
            ty,
            Gc::<Type>::downcast(target).expect("validated exception class"),
        )
    }
}

/// Normalizes an explicit exception and cause, then makes the exception pending.
pub(crate) fn raise_exception(
    vm: &mut VmThread,
    exception: Value,
    cause: Option<Value>,
) -> PyResult<Value> {
    let requested = Gc::<Type>::downcast(exception);
    let mut exception = normalize(&mut vm.rt, exception, RaisePart::Exception)?;
    if let Some(cause) = cause {
        let cause = if cause.is_none() {
            cause
        } else {
            normalize(&mut vm.rt, cause, RaisePart::Cause)?
        };
        set_exception_field(&mut vm.rt, exception, Name::Cause, cause)?;
    }
    if let Some(class) = requested
        && !mro::is_subtype(vm.rt.type_of(exception), class)
    {
        // PyErr_SetObject normalizes a foreign exception returned by __new__
        // after assigning its cause. The replacement does not inherit that cause.
        let callable = class.value(&vm.rt);
        exception = call::call(&mut vm.rt, callable, &[exception], Value::NONE)?;
        check_constructed(&mut vm.rt, callable, exception, ConstructedType::Name)?;
    }
    Err(vm.rt.raise_value(exception))
}

#[derive(Clone, Copy)]
enum RaisePart {
    Exception,
    Cause,
}

fn normalize(rt: &mut Rt, value: Value, part: RaisePart) -> PyResult<Value> {
    if let Some(class) = Gc::<Type>::downcast(value) {
        if !class.has_flags(TypeFlags::BASE_EXC_SUBCLASS) {
            cold_path();
            return Err(invalid_raise(rt, part));
        }
        // A class whose call is exactly its native constructor (every builtin exception and
        // subclasses that keep its `__new__`/`__init__`) is constructed without the generic
        // class call, as `CALL_BUILTIN_TYPE` does.
        let instance = match objects::typeops::direct_construct(rt, class) {
            Some(construct) => construct(rt, class, &[])?,
            None => call::call(rt, value, &[], Value::NONE)?,
        };
        check_constructed(rt, value, instance, ConstructedType::Repr)?;
        return Ok(instance);
    }
    if rt.has_type_flags(value, TypeFlags::BASE_EXC_SUBCLASS) {
        Ok(value)
    } else {
        cold_path();
        Err(invalid_raise(rt, part))
    }
}

#[derive(Clone, Copy)]
enum ConstructedType {
    Repr,
    Name,
}

fn check_constructed(
    rt: &mut Rt,
    class: Value,
    instance: Value,
    style: ConstructedType,
) -> PyResult<()> {
    if rt.has_type_flags(instance, TypeFlags::BASE_EXC_SUBCLASS) {
        return Ok(());
    }
    let class_text = repr::repr(rt, class)?;
    let returned_text = match style {
        ConstructedType::Repr => {
            let returned = rt.type_of(instance).value(rt);
            let text = repr::repr(rt, returned)?;
            Gc::<Str>::downcast(text)
                .expect("repr returns str")
                .to_string()
        }
        ConstructedType::Name => rt.type_name(instance).to_string(),
    };
    let class_text = Gc::<Str>::downcast(class_text).expect("repr returns str");
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "calling {} should have returned an instance of BaseException, not {returned_text}",
            *class_text
        ),
    ))
}

fn invalid_raise(rt: &mut Rt, part: RaisePart) -> Raised {
    let message = match part {
        RaisePart::Exception => "exceptions must derive from BaseException",
        RaisePart::Cause => "exception causes must derive from BaseException",
    };
    rt.raise(Exc::TypeError, message)
}

fn is_group(rt: &Rt, exception: Value) -> bool {
    mro::is_subtype(
        rt.type_of(exception),
        rt.ty(BuiltinType::BaseExceptionGroup),
    )
}

/// Splits a group for `except*`, updating the handled exception only after success.
pub(crate) fn split_group(
    vm: &mut VmThread,
    exception: Value,
    target: Value,
) -> PyResult<(Value, Value)> {
    validate_target(&mut vm.rt, target, MatchKind::Star)?;
    let result = if exception.is_none() {
        (Value::NONE, Value::NONE)
    } else if matches_target(&vm.rt, exception, target) {
        if is_group(&vm.rt, exception) {
            (exception, Value::NONE)
        } else {
            let members = tuple::from_slice(&mut vm.rt, &[exception])?;
            let wrapped = new_group(&mut vm.rt, members)?;
            // An individual exception is wrapped at the except-star header:
            // CPython records that location on the wrapper, not on its leaf.
            let base = vm.rt.th.base;
            // SAFETY: split_group runs from a published opcode slow path in a live frame.
            let function = unsafe { frame::header(base, FUNC_SLOT) };
            let code = Gc::<Function>::exact(function)
                .expect("every frame holds a function")
                .code();
            // SAFETY: the published instruction belongs to the running frame's code.
            let pc = unsafe { code.pc_of(vm.rt.th.pc) };
            // SAFETY: `base` is the live frame running `function`, at `pc`.
            let (entry, _) =
                unsafe { new_entry_at(vm, Value::NONE, function, pc, base, true, None) }?;
            set_exception_field(&mut vm.rt, wrapped, Name::Traceback, entry)?;
            (wrapped, Value::NONE)
        }
    } else if is_group(&vm.rt, exception) {
        let key = intern::intern_static(&mut vm.rt, "split")?;
        let method = attribute::getattr(&mut vm.rt, exception, key)?;
        let pair = call::call(&mut vm.rt, method, &[target], Value::NONE)?;
        let Some(pair) = Gc::<Tuple>::downcast(pair) else {
            return Err(vm.rt.raise(
                Exc::TypeError,
                format_args!(
                    "{}.split must return a tuple, not {}",
                    vm.rt.type_name(exception),
                    vm.rt.type_name(pair)
                ),
            ));
        };
        // CHECK_EG_MATCH accepts a longer tuple, consuming its first two entries.
        if tuple::len(pair) < 2 {
            return Err(vm.rt.raise(
                Exc::TypeError,
                format_args!(
                    "{}.split must return a 2-tuple, got tuple of size {}",
                    vm.rt.type_name(exception),
                    tuple::len(pair)
                ),
            ));
        }
        (tuple::item(pair, 0), tuple::item(pair, 1))
    } else {
        (Value::NONE, exception)
    };
    if !result.0.is_none() {
        vm.set_top_handled(result.0);
    }
    Ok(result)
}

/// Calls the builtin group constructor, selecting `ExceptionGroup` when every member permits it.
fn new_group(rt: &mut Rt, members: Value) -> PyResult<Value> {
    let class = rt.ty(BuiltinType::BaseExceptionGroup).value(rt);
    let message = rt.shared().consts.empty_str;
    call::call(rt, class, &[message, members], Value::NONE)
}

#[derive(Clone, Copy)]
struct Metadata {
    traceback: Value,
    cause: Value,
    context: Value,
}

impl Metadata {
    fn of(rt: &mut Rt, exception: Value) -> PyResult<Self> {
        Ok(Self {
            traceback: exception_field(rt, exception, Name::Traceback)?,
            cause: exception_field(rt, exception, Name::Cause)?,
            context: exception_field(rt, exception, Name::Context)?,
        })
    }

    fn matches(self, rt: &mut Rt, exception: Value) -> PyResult<bool> {
        if !rt.has_type_flags(exception, TypeFlags::BASE_EXC_SUBCLASS) {
            return Ok(false);
        }
        let other = Self::of(rt, exception)?;
        Ok(self.traceback == other.traceback
            && self.cause == other.cause
            && self.context == other.context)
    }
}

/// Recombines newly raised errors and the original-tree projection of reraised leaves.
///
/// `raised` is the list of exceptions the `except*` clauses raised (CPython's
/// `_PyExc_PrepReraiseStar(orig, excs)`).
///
/// # Panics
/// When `raised` is not an exact `list`.
///
/// # Errors
/// What building the result group raises.
pub fn merge_group(vm: &mut VmThread, original: Value, raised: Value) -> PyResult<Value> {
    let raised = Gc::<List>::exact(raised).expect("the compiler builds the raised-exceptions list");
    if list::len(raised) == 0
        || (list::len(raised) == 1 && list::item_at(raised, 0) == Some(Value::NONE))
    {
        return Ok(Value::NONE);
    }
    let metadata = if is_group(&vm.rt, original) {
        Some(Metadata::of(&mut vm.rt, original)?)
    } else {
        None
    };
    // The common zero/one-new-exception cases need no accumulator allocation.
    // Lists are created only for multiple new errors or an original-tree projection.
    let mut first = Value::NONE;
    let mut fresh = Value::NONE;
    let mut leaves = Value::NONE;
    let mut index = 0;
    while let Some(exception) = list::item_at(raised, index) {
        index += 1;
        if exception.is_none() {
            continue;
        }
        let reraised = if let Some(metadata) = metadata {
            metadata.matches(&mut vm.rt, exception)?
        } else {
            false
        };
        if reraised {
            if leaves.is_none() {
                leaves = list::from_slice(&mut vm.rt, &[])?;
            }
            append_leaves(
                &mut vm.rt,
                Gc::<List>::exact(leaves).expect("leaf list"),
                exception,
            )?;
        } else {
            append_new(&mut vm.rt, &mut first, &mut fresh, exception)?;
        }
    }
    if !leaves.is_none() {
        let predicate = leaf_matcher(&mut vm.rt, leaves)?;
        let name = intern::intern_static(&mut vm.rt, "subgroup")?;
        let base = vm.rt.ty(BuiltinType::BaseExceptionGroup);
        let key = Gc::<Str>::exact(name).expect("interned str");
        let method = mro::lookup(base, key).expect("BaseExceptionGroup.subgroup exists");
        // Use the base implementation, not an overridden subgroup, while its
        // ordinary derive dispatch preserves custom group subclasses and metadata.
        let projected =
            call::call_method_value(&mut vm.rt, method, original, &[predicate], Value::NONE)?;
        if !projected.is_none() {
            append_new(&mut vm.rt, &mut first, &mut fresh, projected)?;
        }
    }
    if fresh.is_none() {
        Ok(first)
    } else {
        new_group(&mut vm.rt, fresh)
    }
}

fn append_new(rt: &mut Rt, first: &mut Value, list: &mut Value, exception: Value) -> PyResult<()> {
    if first.is_none() {
        *first = exception;
    } else if list.is_none() {
        *list = list::from_slice(rt, &[*first, exception])?;
    } else {
        list::append(
            rt,
            Gc::<List>::exact(*list).expect("raised list"),
            exception,
        )?;
    }
    Ok(())
}

fn leaf_matcher(rt: &mut Rt, leaves: Value) -> PyResult<Value> {
    let list = Gc::<List>::exact(leaves).expect("leaf list");
    rooted(rt, 1, |rt, slots| {
        slots.set(0, leaves);
        let count = list::len(list);
        let sorted = tuple::new_uninitialized(rt, count)?;
        if count != 0 {
            // SAFETY: this tuple is private, with `count` initialized inline items. Reading
            // the leaf list and sorting by Value::id cannot reenter Python or collect.
            let items = unsafe {
                core::slice::from_raw_parts_mut(sorted.as_ptr().add(1).cast::<Value>(), count)
            };
            for (index, item) in items.iter_mut().enumerate() {
                *item = list::item_at(list, index).expect("private leaf list is unchanged");
            }
            items.sort_unstable_by_key(|value| value.id());
            rt.barrier(sorted);
        }
        slots.set(0, sorted.value(rt));
        descr::new_native_function(rt, &LEAF_MATCHER, slots[0])
    })
}

fn group_children(rt: &mut Rt, exception: Value) -> PyResult<Gc<Tuple>> {
    let name = intern::intern_static(rt, "exceptions")?;
    let base = rt.ty(BuiltinType::BaseExceptionGroup);
    let key = Gc::<Str>::exact(name).expect("interned str");
    let descriptor = mro::lookup(base, key).expect("BaseExceptionGroup.exceptions exists");
    let owner = base.value(rt);
    let members = slots::descr_get(rt, descriptor, Some(exception), owner)?;
    Ok(Gc::<Tuple>::downcast(members).expect("a group stores an immutable exception tuple"))
}

fn append_leaves(rt: &mut Rt, leaves: Gc<List>, exception: Value) -> PyResult<()> {
    rt.check_native_stack(" in exceptiongroup_split")?;
    if !is_group(rt, exception) {
        return list::append(rt, leaves, exception);
    }
    let children = group_children(rt, exception)?;
    for index in 0..tuple::len(children) {
        append_leaves(rt, leaves, tuple::item(children, index))?;
    }
    Ok(())
}

static LEAF_MATCHER: MethodDef =
    MethodDef::method("_match_exception_leaf", NativeFn::OneArg(matches_leaf));

#[expect(
    clippy::unnecessary_wraps,
    reason = "NativeFn callbacks must return PyResult"
)]
fn matches_leaf(_rt: &mut Rt, this: Value, candidate: Value) -> PyResult<Value> {
    let leaves =
        Gc::<Tuple>::exact(this).expect("private matcher is bound to its sorted leaf tuple");
    let identity = candidate.id();
    let mut low = 0;
    let mut high = tuple::len(leaves);
    while low < high {
        let middle = low + (high - low) / 2;
        let found = tuple::item(leaves, middle).id();
        if found == identity {
            return Ok(Value::TRUE);
        }
        if found < identity {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    Ok(Value::FALSE)
}

/// Looks up both context methods on the type and invokes the bound enter method.
pub(crate) fn enter_with(vm: &mut VmThread, manager: Value) -> PyResult<(Value, Value)> {
    if let Some(enter) = vm.rt.type_of(manager).lock_enter.get()
        && let Some(exit) = enter(&mut vm.rt, manager)
    {
        return exit.map(|exit| (exit, Value::TRUE));
    }
    let exit = special_context(&mut vm.rt, manager, Slot::Exit)?;
    let enter = special_context(&mut vm.rt, manager, Slot::Enter)?;
    let entered = call::call(&mut vm.rt, enter, &[], Value::NONE)?;
    Ok((exit, entered))
}

/// The bound special method `slot` (`__enter__`/`__exit__`) of a context manager, or
/// CPython's `TypeError`, which names the type fully qualified (`%T`: `module.qualname`, the
/// module omitted for `builtins` and `__main__`).
pub(crate) fn special_context(rt: &mut Rt, manager: Value, slot: Slot) -> PyResult<Value> {
    if let Some(method) = slots::lookup_special(rt, manager, slot.name())? {
        return Ok(method);
    }
    let name = crate::traceback::qualified_type_name(rt, manager);
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "'{name}' object does not support the context manager protocol (missed {} method)",
            slot.dunder()
        ),
    ))
}

/// Calls a bound exit method with the original exception and its current traceback.
pub(crate) fn exit_with(vm: &mut VmThread, exit: Value, exception: Value) -> PyResult<Value> {
    if exception.is_none() {
        call::call(&mut vm.rt, exit, &[Value::NONE; 3], Value::NONE)
    } else {
        let class = vm.rt.type_of(exception).value(&vm.rt);
        let traceback = exception_field(&mut vm.rt, exception, Name::Traceback)?;
        call::call(
            &mut vm.rt,
            exit,
            &[class, exception, traceback],
            Value::NONE,
        )
    }
}

/// Raises the builtin `AssertionError` without consulting a shadowable Python name.
pub(crate) fn assert_fail(vm: &mut VmThread, message: Option<Value>) -> PyResult<Value> {
    Err(vm.rt.raise(
        Exc::AssertionError,
        message.map_or(ErrArg::Empty, ErrArg::Value),
    ))
}

/// Prints an exception using the default sys.excepthook representation.
pub fn print_exception(vm: &mut VmThread, exception: Value) {
    let text = format_exception(vm, exception);
    crate::traceback::write_to_sys_stderr(vm, &text);
}
