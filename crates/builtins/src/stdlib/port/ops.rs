//! What a port's natives do where their source writes an expression: attribute reads and
//! stores, method calls, truth tests, comparisons with text, `%` and f-string formatting,
//! global reads, and `except` clauses. Each follows the Python operation's protocol, so a
//! native that uses them behaves as the source's line on every input, overrides included.

use objects::compare::{self, RichOp};
use objects::number::{self, BinOp};
use objects::string::{self, Str};
use objects::{Exc, Gc, PyResult, Rt, Type, mro, tuple};
use vm::VmThread;
use vm::binding::{Global, Name, Value, protocol};

/// `obj.name`.
///
/// # Errors
/// What the attribute protocol raises.
#[inline]
pub fn get(rt: &mut Rt, obj: Value, name: &'static Name) -> PyResult<Value> {
    protocol::getattr(rt, obj, name)
}

/// `obj.name = value`.
///
/// # Errors
/// What the attribute protocol raises.
#[inline]
pub fn set(rt: &mut Rt, obj: Value, name: &'static Name, value: Value) -> PyResult<()> {
    protocol::setattr(rt, obj, name, value)
}

/// `hasattr(obj, name)`.
///
/// # Errors
/// What the attribute protocol raises other than `AttributeError`.
pub fn has(rt: &mut Rt, obj: Value, name: &'static Name) -> PyResult<bool> {
    let key = name.get(rt)?;
    Ok(objects::attribute::getattr_opt(rt, obj, key)?.is_some())
}

/// `getattr(obj, name, default)`.
///
/// # Errors
/// What the attribute protocol raises other than `AttributeError`.
pub fn get_or(rt: &mut Rt, obj: Value, name: &'static Name, default: Value) -> PyResult<Value> {
    let key = name.get(rt)?;
    Ok(objects::attribute::getattr_opt(rt, obj, key)?.unwrap_or(default))
}

/// `obj.name(*args)`.
///
/// # Errors
/// What the lookup or the call raises.
#[inline]
pub fn call(rt: &mut Rt, obj: Value, name: &'static Name, args: &[Value]) -> PyResult<Value> {
    protocol::call_method(rt, obj, name, args, Value::NONE)
}

/// `obj.name(*args)` where `def` is the port's own native for `name`: when the lookup finds
/// `def` itself, unshadowed, `direct` runs its Rust body without binding a call; anything else
/// (an override, an instance attribute, a replaced method) is called as the source calls it.
/// `args` were evaluated before the lookup, so they must not depend on it.
///
/// # Errors
/// What the lookup, the call or `direct` raises.
#[inline]
pub fn invoke(
    rt: &mut Rt,
    obj: Value,
    name: &'static Name,
    def: &'static objects::MethodDef,
    args: &[Value],
    direct: impl FnOnce(&mut Rt) -> PyResult<Value>,
) -> PyResult<Value> {
    let found = protocol::method(rt, obj, name)?;
    if found.is(def) {
        return direct(rt);
    }
    found.call(rt, args, Value::NONE)
}

/// `callable(*args, **dict(zip(names, values)))`: positional `args`, then keyword arguments
/// named by `names`, one per trailing value of `args`.
///
/// # Errors
/// What the call raises.
pub fn call_keywords(
    rt: &mut Rt,
    callable: Value,
    args: &[Value],
    names: &[&'static Name],
) -> PyResult<Value> {
    let mut keys = Vec::with_capacity(names.len());
    for name in names {
        keys.push(name.get(rt)?);
    }
    let kwnames = tuple::from_slice(rt, &keys)?;
    objects::call::call(rt, callable, args, kwnames)
}

/// The truth value of `value` (`if value:`).
///
/// # Errors
/// What `__bool__` or `__len__` raises.
#[inline]
pub fn truthy(rt: &mut Rt, value: Value) -> PyResult<bool> {
    number::truthy(rt, value)
}

/// The interned string `name`, as a literal of the source.
///
/// # Errors
/// Allocation failures the first time.
#[inline]
pub fn text(rt: &mut Rt, name: &'static Name) -> PyResult<Value> {
    name.get(rt)
}

/// `value <op> literal`, as a truth value.
///
/// # Errors
/// What the comparison or its truth test raises.
pub fn compare_text(
    rt: &mut Rt,
    value: Value,
    op: RichOp,
    literal: &'static Name,
) -> PyResult<bool> {
    let literal = literal.get(rt)?;
    compare::compare_bool(rt, value, literal, op)
}

/// `value.lower() == literal`, for an ASCII lower-case `literal`: compared in place for an
/// ASCII `str` (whose `lower()` is the ASCII mapping), else through the method.
///
/// # Errors
/// What `lower()` or the comparison raises.
pub fn lower_equals(rt: &mut Rt, value: Value, literal: &'static Name) -> PyResult<bool> {
    if let Some(found) = Gc::<Str>::exact(value)
        && let Some(units) = string::narrow_units(&found).filter(|_| string::is_ascii(found))
    {
        return Ok(units.eq_ignore_ascii_case(literal.text().as_bytes()));
    }
    static LOWER: Name = Name::new("lower");
    let lowered = call(rt, value, &LOWER, &[])?;
    let literal = literal.get(rt)?;
    compare::eq(rt, lowered, literal)
}

/// `a + b`.
///
/// # Errors
/// What the operator raises.
#[inline]
pub fn add(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    number::binary_op(rt, BinOp::Add, a, b)
}

/// `template % args`, `args` a tuple of `values`.
///
/// # Errors
/// What the formatting raises.
pub fn percent(rt: &mut Rt, template: &'static Name, values: &[Value]) -> PyResult<Value> {
    let template = template.get(rt)?;
    let args = tuple::from_slice(rt, values)?;
    number::binary_op(rt, BinOp::Mod, template, args)
}

/// An f-string of `parts`: each part formatted as `{part}` formats it, then joined.
///
/// # Errors
/// What a part's `__format__` raises.
pub fn fstring(rt: &mut Rt, parts: &[Value]) -> PyResult<Value> {
    // The texts stay rooted while later parts format and the join allocates, either of which
    // can collect (docs/contracts/gc.md, rule G1).
    objects::runtime::try_rooted(rt, parts.len(), |rt, texts| {
        for (index, &part) in parts.iter().enumerate() {
            texts.set(index, objects::format::format_value(rt, part, Value::UNBOUND, 0)?);
        }
        let empty = string::from_str(rt, "")?;
        let empty = Gc::<Str>::exact(empty).expect("a new string");
        string::join_utf16(rt, empty, texts)
    })
}

/// The `bytes` object `value` when its type is exactly `bytes`.
#[inline]
pub fn exact_bytes(rt: &Rt, value: Value) -> Option<Gc<objects::bytes::Bytes>> {
    if rt.is_exact(value, objects::BuiltinType::Bytes) {
        Gc::downcast(value)
    } else {
        None
    }
}

/// `str(value)`.
///
/// # Errors
/// What `__str__` raises.
#[inline]
pub fn to_str(rt: &mut Rt, value: Value) -> PyResult<Value> {
    objects::repr::to_str(rt, value)
}

/// A global of a port's module, read at call time through a cell cached on the module dict's
/// keys version ([`vm::binding::Global`]).
#[derive(Debug)]
pub struct ModuleGlobal {
    cell: Global,
    /// The port module's name, which finds the module a native's owner was defined in.
    module: &'static str,
    name: Name,
}

impl ModuleGlobal {
    /// The global `name` of the port module `module`.
    pub const fn new(module: &'static str, name: &'static str) -> Self {
        Self {
            cell: Global::new(module, name),
            module,
            name: Name::new(name),
        }
    }
}

/// The global `global` of the module `owner` belongs to ([`Global::get_for`]: a native passes
/// its receiver; one no port module claims reads the module named by `global`), as that
/// module's code reads it: a `lazy import` placeholder is resolved (and replaced in the
/// namespace, as a global load does); a name the module lacks is the builtin of that name,
/// else `NameError`.
///
/// # Errors
/// `NameError`; what resolving a lazy import raises.
pub fn global(rt: &mut Rt, owner: Value, global: &'static ModuleGlobal) -> PyResult<Value> {
    let value = match global.cell.get_for(rt, owner) {
        Ok(value) => value,
        Err(_) if rt.catch(Exc::AttributeError) => {
            // SAFETY: natives run in the VmThread whose runtime they receive.
            let vm = unsafe { VmThread::from_rt(rt) };
            return super::builtin(vm, global.name.text());
        }
        Err(raised) => return Err(raised),
    };
    if !vm::import::is_lazy(value) {
        return Ok(value);
    }
    let module = match protocol::defining_module_named(rt, owner, global.module) {
        Some((module, _)) => module,
        None => global.cell.module(rt)?,
    };
    let key = global.name.get(rt)?;
    let namespace = objects::attribute::getattr(rt, module, rt.name(objects::Name::Dict))?;
    // SAFETY: as above.
    let vm = unsafe { VmThread::from_rt(rt) };
    vm::import::reify(vm, value, key, namespace)
}

/// `isinstance(value, class)`, `class` a class or a tuple of them as an `except` clause
/// names them.
///
/// # Errors
/// What the check raises for an unusual `class`.
pub fn isinstance(rt: &mut Rt, value: Value, class: Value) -> PyResult<bool> {
    if let Some(class) = Gc::<Type>::downcast(class) {
        return Ok(mro::is_subtype(rt.type_of(value), class));
    }
    objects::typeops::isinstance(rt, value, class)
}

/// Runs `handler` as an `except` clause runs on `exception`, which the caller took from the
/// runtime: `exception` is `sys.exception()` (and the context of what `handler` raises) until
/// `handler` returns, then the previously handled exception is again.
///
/// # Errors
/// What `handler` raises.
pub fn with_handled<R>(
    rt: &mut Rt,
    exception: Value,
    handler: impl FnOnce(&mut Rt) -> PyResult<R>,
) -> PyResult<R> {
    // SAFETY: natives run in the VmThread whose runtime they receive.
    let vm = unsafe { VmThread::from_rt(rt) };
    let saved = vm.top_handled();
    vm.set_top_handled(exception);
    let result = handler(&mut vm.rt);
    // SAFETY: as above.
    unsafe { VmThread::from_rt(rt) }.set_top_handled(saved);
    result
}

/// `raise class(*args)`: the error to return, with the instance pending; what making the
/// instance raised instead if it failed.
pub fn raise_new(rt: &mut Rt, class: Value, args: &[Value]) -> objects::Raised {
    match objects::call::call(rt, class, args, Value::NONE) {
        Ok(instance) => rt.raise_value(instance),
        Err(raised) => raised,
    }
}

/// `raise class(*args)` inside the `except` clause handling `handled`: the new exception's
/// `__context__` is `handled`, as a `raise` statement in the clause sets it.
pub fn raise_in_handler(
    rt: &mut Rt,
    handled: Value,
    class: Value,
    args: &[Value],
) -> objects::Raised {
    let instance = match objects::call::call(rt, class, args, Value::NONE) {
        Ok(instance) => instance,
        Err(raised) => return raised,
    };
    if instance != handled
        && let Err(raised) =
            vm::traceback::set_exception_field(rt, instance, objects::Name::Context, handled)
    {
        return raised;
    }
    rt.raise_value(instance)
}

/// The `N` items of `value` (`a, b, c = value`), with the unpacking statement's errors.
///
/// # Errors
/// What iteration raises; `ValueError` for a wrong count.
pub fn unpack<const N: usize>(rt: &mut Rt, value: Value) -> PyResult<[Value; N]> {
    let iterator = objects::container::iter(rt, value)?;
    let mut items = [Value::NONE; N];
    for (index, slot) in items.iter_mut().enumerate() {
        match objects::container::next(rt, iterator)? {
            Some(item) => *slot = item,
            None => {
                return Err(rt.raise(
                    Exc::ValueError,
                    format!("not enough values to unpack (expected {N}, got {index})"),
                ));
            }
        }
    }
    if objects::container::next(rt, iterator)?.is_some() {
        return Err(rt.raise(
            Exc::ValueError,
            format!("too many values to unpack (expected {N})"),
        ));
    }
    Ok(items)
}
