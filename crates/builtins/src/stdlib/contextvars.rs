//! Native context variables with an immutable, bitmap-compressed 32-way HAMT.
//!
//! Copies share their root (O(1)); updates copy only a hash path (at most seven
//! levels). Nodes, collision buckets, iterator stacks and token references are GC
//! objects, so neither Rust-owned value buffers nor reference-counted side heaps
//! are needed. Hash chunks and their iteration order follow CPython's HAMT.

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, Type, TypeFlags, call,
    compare, descr, hashing, instance, int, intern, repr,
};
use vm::exec::CURRENT_CONTEXT;
use vm::{StateKey, TypeKey, VmThread};

use crate::{generics, module};

/// Registry identity of `_contextvars.Context`.
pub static CONTEXT_TYPE: TypeKey = TypeKey::new("_contextvars.Context");
/// Registry identity of `_contextvars.ContextVar`.
pub static CONTEXT_VAR_TYPE: TypeKey = TypeKey::new("_contextvars.ContextVar");
/// Registry identity of `_contextvars.Token`.
pub static TOKEN_TYPE: TypeKey = TypeKey::new("_contextvars.Token");
/// Registry identity of the singleton's `Token.MISSING` type.
pub static TOKEN_MISSING_TYPE: TypeKey = TypeKey::new("Token.MISSING");
/// Registry identity of the context key iterator.
pub static KEYS_TYPE: TypeKey = TypeKey::new("contextvars.keys");
/// Registry identity of the context value iterator.
pub static VALUES_TYPE: TypeKey = TypeKey::new("contextvars.values");
/// Registry identity of the context item iterator.
pub static ITEMS_TYPE: TypeKey = TypeKey::new("contextvars.items");
/// Registry identity of construction-private, immutable HAMT nodes.
pub static HAMT_NODE_TYPE: TypeKey = TypeKey::new("contextvars.hamt_node");
/// Per-interpreter canonical `Token.MISSING` singleton.
pub static TOKEN_MISSING: StateKey = StateKey::new("contextvars.Token.MISSING");
/// Per-interpreter stack (a list) of the contexts `PyContext_Enter` replaced, `None` standing
/// for "no context yet"; `PyContext_Exit` pops it.
pub static CAPI_PREVIOUS: StateKey = StateKey::new("contextvars.capi_previous");

// Context fields.
const ROOT: usize = 0;
const SIZE: usize = 1;
const ENTERED: usize = 2;
// ContextVar fields.
const VAR_NAME: usize = 0;
const VAR_DEFAULT: usize = 1;
const VAR_HASH: usize = 2;
// Token fields.
const TOKEN_CONTEXT: usize = 0;
const TOKEN_VAR: usize = 1;
const TOKEN_OLD: usize = 2;
const TOKEN_USED: usize = 3;
// Immutable node fields. HASH_OR_BITMAP holds a folded hash on leaves and
// collisions, and a bitmap on branches. PAYLOAD is a key or an immutable tuple.
const NODE_KIND: usize = 0;
const HASH_OR_BITMAP: usize = 1;
const PAYLOAD: usize = 2;
const LEAF_VALUE: usize = 3;
const LEAF: i64 = 0;
const COLLISION: i64 = 1;
const BRANCH: i64 = 2;
// Iterators keep the immutable root plus a bounded depth-first traversal stack.
const ITER_SIZE: usize = 1;
const ITER_DEPTH: usize = 2;
const ITER_NODES: usize = 3;
const MAX_DEPTH: usize = 8;
const ITER_INDICES: usize = ITER_NODES + MAX_DEPTH;
const ITER_FIELDS: u16 = (ITER_INDICES + MAX_DEPTH) as u16;

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(key)
        .expect("_contextvars types initialized")
}

fn exact(rt: &mut Rt, value: Value, key: &'static TypeKey) -> bool {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.is_registered_exact(value, key)
}

fn field(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this)
        .expect("contextvars fixed fields")
        .get(index)
}

fn store(rt: &Rt, this: Value, index: usize, value: Value) {
    rt.fields(this)
        .expect("contextvars fixed fields")
        .set(rt, index, value);
}

const fn small(value: usize) -> Value {
    Value::int(value as i64).expect("allocated object sizes fit immediate integers")
}

fn allocate(rt: &mut Rt, key: &'static TypeKey, values: &[Value]) -> PyResult<Value> {
    let ty = registered(rt, key);
    let result = instance::new(rt, ty)?;
    for (index, &value) in values.iter().enumerate() {
        store(rt, result, index, value);
    }
    Ok(result)
}

fn new_context(rt: &mut Rt, root: Value, size: Value) -> PyResult<Value> {
    allocate(rt, &CONTEXT_TYPE, &[root, size, Value::FALSE])
}

fn context_state(rt: &mut Rt) -> Value {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.state(&CURRENT_CONTEXT)
}

fn current_context(rt: &mut Rt) -> PyResult<Value> {
    let current = context_state(rt);
    if !current.is_unbound() {
        return Ok(current);
    }
    let current = new_context(rt, Value::NONE, small(0))?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.set_state(&CURRENT_CONTEXT, current);
    Ok(current)
}

/// Drops the running thread's current context, as `PyThreadState_Clear` does when a thread
/// ends; true when that context held any variable.
pub fn clear_thread_context(vm: &mut VmThread) -> bool {
    let context = vm.state(&CURRENT_CONTEXT);
    if context.is_unbound() {
        return false;
    }
    vm.set_state(&CURRENT_CONTEXT, Value::UNBOUND);
    field(&vm.rt, context, SIZE) != small(0)
}

fn missing(rt: &mut Rt) -> Value {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.state(&TOKEN_MISSING)
}

fn tuple_value(value: Value) -> Gc<Tuple> {
    Gc::<Tuple>::exact(value).expect("immutable HAMT tuple")
}

fn node(rt: &mut Rt, kind: i64, hash: u32, payload: Value, value: Value) -> PyResult<Value> {
    allocate(
        rt,
        &HAMT_NODE_TYPE,
        &[
            Value::int(kind).expect("node tag"),
            Value::int(i64::from(hash)).expect("32-bit hash"),
            payload,
            value,
        ],
    )
}

fn kind(rt: &Rt, root: Value) -> i64 {
    field(rt, root, NODE_KIND).as_int()
}

fn node_hash(rt: &Rt, root: Value) -> u32 {
    field(rt, root, HASH_OR_BITMAP).as_int() as u32
}

fn variable_hash(rt: &Rt, var: Value) -> u32 {
    let hash = int::to_i64(field(rt, var, VAR_HASH)).expect("ContextVar hash is i64");
    let folded = (hash as u32) ^ ((hash >> 32) as u32);
    if folded == u32::MAX {
        u32::MAX - 1
    } else {
        folded
    }
}

const fn branch_bit(hash: u32, shift: u32) -> u32 {
    1 << ((hash >> shift) & 31)
}

const fn child_index(bitmap: u32, bit: u32) -> usize {
    (bitmap & bit.wrapping_sub(1)).count_ones() as usize
}

// Allocate a private tuple and fill it without exposing a mutable Python tuple.
fn splice(
    rt: &mut Rt,
    source: Gc<Tuple>,
    start: usize,
    removed: usize,
    inserted: &[Value],
) -> PyResult<Value> {
    let count = tuple::len(source) - removed + inserted.len();
    let result = tuple::new_uninitialized(rt, count)?;
    // SAFETY: result is construction-private and no element references exist;
    // the three segments below partition its in-bounds elements exactly.
    unsafe {
        for index in 0..start {
            tuple::set_initial_item(rt, result, index, tuple::item(source, index));
        }
        for (index, &value) in inserted.iter().enumerate() {
            tuple::set_initial_item(rt, result, start + index, value);
        }
        for index in start + removed..tuple::len(source) {
            tuple::set_initial_item(
                rt,
                result,
                index - removed + inserted.len(),
                tuple::item(source, index),
            );
        }
    }
    Ok(result.value(rt))
}

fn branch(rt: &mut Rt, bitmap: u32, children: Value) -> PyResult<Value> {
    node(rt, BRANCH, bitmap, children, Value::NONE)
}

fn merge(rt: &mut Rt, left: Value, right: Value, shift: u32) -> PyResult<Value> {
    // Unequal 32-bit hashes diverge by shift 30, bounding recursion to 7 levels.
    let left_bit = branch_bit(node_hash(rt, left), shift);
    let right_bit = branch_bit(node_hash(rt, right), shift);
    let children = match left_bit.cmp(&right_bit) {
        std::cmp::Ordering::Equal => {
            let child = merge(rt, left, right, shift + 5)?;
            tuple::from_slice(rt, &[child])?
        }
        std::cmp::Ordering::Less => tuple::from_slice(rt, &[left, right])?,
        std::cmp::Ordering::Greater => tuple::from_slice(rt, &[right, left])?,
    };
    branch(rt, left_bit | right_bit, children)
}

fn find(rt: &Rt, root: Value, var: Value) -> Option<Value> {
    find_hashed(rt, root, var, variable_hash(rt, var))
}

fn find_hashed(rt: &Rt, mut root: Value, var: Value, hash: u32) -> Option<Value> {
    let mut shift = 0;
    while !root.is_none() {
        match kind(rt, root) {
            LEAF => return (field(rt, root, PAYLOAD) == var).then(|| field(rt, root, LEAF_VALUE)),
            COLLISION => {
                let pairs = tuple_value(field(rt, root, PAYLOAD));
                return (0..tuple::len(pairs))
                    .step_by(2)
                    .find(|&index| tuple::item(pairs, index) == var)
                    .map(|index| tuple::item(pairs, index + 1));
            }
            BRANCH => {
                let bit = branch_bit(hash, shift);
                let bitmap = node_hash(rt, root);
                if bitmap & bit == 0 {
                    return None;
                }
                let children = tuple_value(field(rt, root, PAYLOAD));
                root = tuple::item(children, child_index(bitmap, bit));
                shift += 5;
            }
            _ => unreachable!("private HAMT node tag"),
        }
    }
    None
}

fn assoc(
    rt: &mut Rt,
    root: Value,
    var: Value,
    value: Value,
    hash: u32,
    shift: u32,
) -> PyResult<Value> {
    if root.is_none() {
        return node(rt, LEAF, hash, var, value);
    }
    match kind(rt, root) {
        LEAF if field(rt, root, PAYLOAD) == var => {
            if field(rt, root, LEAF_VALUE) == value {
                Ok(root)
            } else {
                node(rt, LEAF, hash, var, value)
            }
        }
        LEAF | COLLISION if node_hash(rt, root) != hash => {
            let added = node(rt, LEAF, hash, var, value)?;
            merge(rt, root, added, shift)
        }
        LEAF => {
            let pairs = tuple::from_slice(
                rt,
                &[
                    field(rt, root, PAYLOAD),
                    field(rt, root, LEAF_VALUE),
                    var,
                    value,
                ],
            )?;
            node(rt, COLLISION, hash, pairs, Value::NONE)
        }
        COLLISION => {
            let pairs = tuple_value(field(rt, root, PAYLOAD));
            let index = (0..tuple::len(pairs))
                .step_by(2)
                .find(|&index| tuple::item(pairs, index) == var);
            let pairs = if let Some(index) = index {
                if tuple::item(pairs, index + 1) == value {
                    return Ok(root);
                }
                splice(rt, pairs, index + 1, 1, &[value])?
            } else {
                splice(rt, pairs, tuple::len(pairs), 0, &[var, value])?
            };
            node(rt, COLLISION, hash, pairs, Value::NONE)
        }
        BRANCH => {
            let bitmap = node_hash(rt, root);
            let bit = branch_bit(hash, shift);
            let index = child_index(bitmap, bit);
            let children = tuple_value(field(rt, root, PAYLOAD));
            let old = if bitmap & bit == 0 {
                Value::NONE
            } else {
                tuple::item(children, index)
            };
            let new = assoc(rt, old, var, value, hash, shift + 5)?;
            if old == new {
                return Ok(root);
            }
            let children = splice(rt, children, index, usize::from(!old.is_none()), &[new])?;
            branch(rt, bitmap | bit, children)
        }
        _ => unreachable!("private HAMT node tag"),
    }
}

fn without(rt: &mut Rt, root: Value, var: Value, hash: u32, shift: u32) -> PyResult<Value> {
    if root.is_none() {
        return Ok(root);
    }
    match kind(rt, root) {
        LEAF => Ok(if field(rt, root, PAYLOAD) == var {
            Value::NONE
        } else {
            root
        }),
        COLLISION => {
            let pairs = tuple_value(field(rt, root, PAYLOAD));
            let Some(index) = (0..tuple::len(pairs))
                .step_by(2)
                .find(|&index| tuple::item(pairs, index) == var)
            else {
                return Ok(root);
            };
            if tuple::len(pairs) == 4 {
                let remaining = 2 - index;
                return node(
                    rt,
                    LEAF,
                    node_hash(rt, root),
                    tuple::item(pairs, remaining),
                    tuple::item(pairs, remaining + 1),
                );
            }
            let pairs = splice(rt, pairs, index, 2, &[])?;
            node(rt, COLLISION, node_hash(rt, root), pairs, Value::NONE)
        }
        BRANCH => {
            let bitmap = node_hash(rt, root);
            let bit = branch_bit(hash, shift);
            if bitmap & bit == 0 {
                return Ok(root);
            }
            let index = child_index(bitmap, bit);
            let children = tuple_value(field(rt, root, PAYLOAD));
            let old = tuple::item(children, index);
            let new = without(rt, old, var, hash, shift + 5)?;
            if old == new {
                return Ok(root);
            }
            let children = if new.is_none() {
                splice(rt, children, index, 1, &[])?
            } else {
                splice(rt, children, index, 1, &[new])?
            };
            let children_tuple = tuple_value(children);
            if tuple::len(children_tuple) == 0 {
                return Ok(Value::NONE);
            }
            if tuple::len(children_tuple) == 1 {
                let child = tuple::item(children_tuple, 0);
                if kind(rt, child) != BRANCH {
                    return Ok(child);
                }
            }
            branch(
                rt,
                if new.is_none() { bitmap & !bit } else { bitmap },
                children,
            )
        }
        _ => unreachable!("private HAMT node tag"),
    }
}

fn update(rt: &mut Rt, context: Value, var: Value, value: Value) -> PyResult<()> {
    let root = field(rt, context, ROOT);
    let hash = variable_hash(rt, var);
    let previous = find_hashed(rt, root, var, hash);
    let size = field(rt, context, SIZE).as_int() as usize;
    let (root, size) = if value.is_missing() {
        if previous.is_none() {
            return Err(rt.raise(Exc::LookupError, var));
        }
        (without(rt, root, var, hash, 0)?, size - 1)
    } else {
        (
            assoc(rt, root, var, value, hash, 0)?,
            size + usize::from(previous.is_none()),
        )
    };
    store(rt, context, ROOT, root);
    store(rt, context, SIZE, small(size));
    Ok(())
}

fn kw_count(names: Value) -> usize {
    Gc::<Tuple>::downcast(names).map_or(0, tuple::len)
}

fn var_new(rt: &mut Rt, _class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = kw_count(names);
    let positional = args.len() - keywords;
    if args.len() > 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "ContextVar() takes at most 2 arguments ({} given)",
                args.len()
            ),
        ));
    }
    if positional != 1 {
        let message = if positional == 0 {
            "exactly"
        } else {
            "at most"
        };
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("ContextVar() takes {message} 1 positional argument ({positional} given)"),
        ));
    }
    let mut default = Value::MISSING;
    if let Some(names) = Gc::<Tuple>::downcast(names) {
        for index in 0..keywords {
            let key = tuple::item(names, index);
            if module::name_is(key, "default") {
                default = args[positional + index];
            } else {
                let text = Gc::<Str>::downcast(key).expect("keyword name");
                let text_string = text.to_string();
                let suggestion = vm::call::suggestion(&text_string, &["default"]);
                return Err(match suggestion {
                    Some(close) => rt.raise(Exc::TypeError, format_args!("ContextVar() got an unexpected keyword argument '{}'. Did you mean '{close}'?", *text)),
                    None => rt.raise(Exc::TypeError, format_args!("ContextVar() got an unexpected keyword argument '{}'", *text)),
                });
            }
        }
    }
    let name = args[0];
    if !rt.has_type_flags(name, TypeFlags::STR_SUBCLASS) {
        return Err(rt.raise(Exc::TypeError, "context variable name must be a str"));
    }
    let result = allocate(rt, &CONTEXT_VAR_TYPE, &[name, default, small(0)])?;
    let object_hash = rt
        .ty(BuiltinType::Object)
        .slot(Slot::Hash)
        .expect("object.__hash__");
    let identity = call::call_method_value(rt, object_hash, result, &[], Value::NONE)?;
    let hash =
        hashing::reserve(int::to_i64(identity).expect("identity hash") ^ hashing::hash(rt, name)?);
    let hash = int::from_i64(rt, hash)?;
    store(rt, result, VAR_HASH, hash);
    Ok(result)
}

fn readonly(rt: &mut Rt, _this: Value, _value: Option<Value>) -> PyResult<()> {
    Err(rt.raise(Exc::AttributeError, "readonly attribute"))
}

fn var_name(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, VAR_NAME))
}

fn var_hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, VAR_HASH))
}

fn var_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = repr::repr(rt, field(rt, this, VAR_NAME))?;
    let name = Gc::<Str>::downcast(name).expect("repr str");
    let default = field(rt, this, VAR_DEFAULT);
    if default.is_missing() {
        string::from_str(
            rt,
            &format!("<ContextVar name={} at {:p}>", *name, this.as_ptr::<()>()),
        )
    } else {
        let default = repr::repr(rt, default)?;
        let default = Gc::<Str>::downcast(default).expect("repr str");
        string::from_str(
            rt,
            &format!(
                "<ContextVar name={} default={} at {:p}>",
                *name,
                *default,
                this.as_ptr::<()>()
            ),
        )
    }
}

/// The value of `var` in the current context, else `default` (`Value::MISSING` when
/// absent), else the variable's own default; `None` when there is none.
fn value_of(rt: &mut Rt, var: Value, default: Value) -> Option<Value> {
    let context = context_state(rt);
    if !context.is_unbound()
        && let Some(value) = find(rt, field(rt, context, ROOT), var)
    {
        return Some(value);
    }
    let default = if default.is_missing() {
        field(rt, var, VAR_DEFAULT)
    } else {
        default
    };
    (!default.is_missing()).then_some(default)
}

fn var_get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let default = args.first().copied().unwrap_or(Value::MISSING);
    value_of(rt, this, default).ok_or_else(|| rt.raise(Exc::LookupError, this))
}

fn var_set(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let context = current_context(rt)?;
    let old = find(rt, field(rt, context, ROOT), this).unwrap_or(Value::MISSING);
    let token = allocate(rt, &TOKEN_TYPE, &[context, this, old, Value::FALSE])?;
    update(rt, context, this, value)?;
    Ok(token)
}

/// The trace bodies (`MethodDef::with_trace`) of `ContextVar.get` and `.set`: the context's
/// mapping is keyed by the variables themselves (identity hashes, no `__eq__`), so neither
/// runs Python, and each completes or raises before an observable effect.
fn trace_var_get(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    (args.len() <= 1 && names.is_none() && traced_state(rt, this)).then(|| var_get(rt, this, args))
}

fn trace_var_set(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    let &[value] = args else {
        return None;
    };
    (names.is_none() && traced_state(rt, this)).then(|| var_set(rt, this, value))
}

/// True when the trace bodies may run: `this` is an exact `ContextVar` and the current
/// context is none yet or an exact `Context` (anything else refuses before any effect).
fn traced_state(rt: &mut Rt, this: Value) -> bool {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let current = vm.state(&CURRENT_CONTEXT);
    vm.is_registered_exact(this, &CONTEXT_VAR_TYPE)
        && (current.is_unbound() || vm.is_registered_exact(current, &CONTEXT_TYPE))
}

fn token_error(rt: &mut Rt, token: Value, exc: Exc, suffix: &'static str) -> objects::Raised {
    let text = repr::repr(rt, token);
    match text {
        Ok(text) => {
            let text = Gc::<Str>::downcast(text).expect("repr str");
            rt.raise(exc, format_args!("{} {suffix}", *text))
        }
        Err(error) => error,
    }
}

fn reset(rt: &mut Rt, var: Value, token: Value) -> PyResult<Value> {
    if !exact(rt, token, &TOKEN_TYPE) {
        let text = repr::repr(rt, token)?;
        let text = Gc::<Str>::downcast(text).expect("repr str");
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("expected an instance of Token, got {}", *text),
        ));
    }
    if field(rt, token, TOKEN_USED) == Value::TRUE {
        return Err(token_error(
            rt,
            token,
            Exc::RuntimeError,
            "has already been used once",
        ));
    }
    if field(rt, token, TOKEN_VAR) != var {
        return Err(token_error(
            rt,
            token,
            Exc::ValueError,
            "was created by a different ContextVar",
        ));
    }
    let context = current_context(rt)?;
    if field(rt, token, TOKEN_CONTEXT) != context {
        return Err(token_error(
            rt,
            token,
            Exc::ValueError,
            "was created in a different Context",
        ));
    }
    store(rt, token, TOKEN_USED, Value::TRUE);
    update(rt, context, var, field(rt, token, TOKEN_OLD))?;
    Ok(Value::NONE)
}

fn var_reset(rt: &mut Rt, this: Value, token: Value) -> PyResult<Value> {
    reset(rt, this, token)
}

fn generic(rt: &mut Rt, this: Value, args: Value) -> PyResult<Value> {
    generics::alias(rt, this, args)
}

fn forbidden_new(rt: &mut Rt, class: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(class).expect("__new__ class");
    Err(rt.raise(
        Exc::TypeError,
        format_args!("cannot create '{}' instances", ty.display_name()),
    ))
}

fn token_new(rt: &mut Rt, _class: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::RuntimeError,
        "Tokens can only be created by ContextVars",
    ))
}

fn token_var(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, TOKEN_VAR))
}

fn token_old(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let old = field(rt, this, TOKEN_OLD);
    Ok(if old.is_missing() { missing(rt) } else { old })
}

fn token_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let var = repr::repr(rt, field(rt, this, TOKEN_VAR))?;
    let var = Gc::<Str>::downcast(var).expect("repr str");
    let used = if field(rt, this, TOKEN_USED) == Value::TRUE {
        " used"
    } else {
        ""
    };
    string::from_str(
        rt,
        &format!("<Token{used} var={} at {:p}>", *var, this.as_ptr::<()>()),
    )
}

const fn token_enter(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

fn token_exit(rt: &mut Rt, this: Value, _args: &[Value]) -> PyResult<Value> {
    reset(rt, field(rt, this, TOKEN_VAR), this)
}

fn missing_repr(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    string::from_str(rt, "<Token.MISSING>")
}

fn context_new(rt: &mut Rt, _class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if !args.is_empty() || kw_count(names) != 0 {
        return Err(rt.raise(Exc::TypeError, "Context() does not accept any arguments"));
    }
    new_context(rt, Value::NONE, small(0))
}

fn context_copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    new_context(rt, field(rt, this, ROOT), field(rt, this, SIZE))
}

/// `PyContext_CopyCurrent`: a copy of the current context (`contextvars.copy_context()`).
pub fn copy_current(rt: &mut Rt) -> PyResult<Value> {
    let current = current_context(rt)?;
    context_copy(rt, current)
}

/// `PyContext_CheckExact`: `value` is a `contextvars.Context`.
pub fn is_context(rt: &mut Rt, value: Value) -> bool {
    exact(rt, value, &CONTEXT_TYPE)
}

fn copy_context(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if kw_count(names) != 0 {
        return Err(rt.raise(
            Exc::TypeError,
            "_contextvars.copy_context() takes no keyword arguments",
        ));
    }
    if !args.is_empty() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "_contextvars.copy_context() takes no arguments ({} given)",
                args.len()
            ),
        ));
    }
    let current = current_context(rt)?;
    context_copy(rt, current)
}

fn context_run(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if args.len() == kw_count(names) {
        return Err(rt.raise(
            Exc::TypeError,
            "run() missing 1 required positional argument",
        ));
    }
    if field(rt, this, ENTERED) == Value::TRUE {
        let text = repr::repr(rt, this)?;
        let text = Gc::<Str>::downcast(text).expect("repr str");
        return Err(rt.raise(
            Exc::RuntimeError,
            format_args!("cannot enter context: {} is already entered", *text),
        ));
    }
    // Replacing the thread's context may drop its last GC root. Unlike a CONT_CONTEXT
    // frame, this native call has no saved word for it while the callback runs.
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, context_state(rt));
        store(rt, this, ENTERED, Value::TRUE);
        // SAFETY: native entry points receive the executing thread's linked runtime.
        unsafe { VmThread::from_rt(rt) }.set_state(&CURRENT_CONTEXT, this);
        let result = call::call(rt, args[0], &args[1..], names);
        // SAFETY: as above.
        unsafe { VmThread::from_rt(rt) }.set_state(&CURRENT_CONTEXT, roots[0]);
        store(rt, this, ENTERED, Value::FALSE);
        result
    })
}

/// The context `callee` enters when it is `Context.run` bound to a `Context` that is not
/// entered: the call an asyncio task step runs in (ADR 0121, `asyncio::probe_step`).
pub fn run_target(rt: &Rt, callee: Value) -> Option<Value> {
    let Some(descr::NativeEntry::Bound { def, bound }) = descr::native_entry(callee) else {
        return None;
    };
    (core::ptr::eq(def, &CONTEXT_METHODS[CONTEXT_RUN]) && field(rt, bound, ENTERED) != Value::TRUE)
        .then_some(bound)
}

/// Whether `value` is `_contextvars.copy_context` itself (a caller may then copy the
/// current context with [`copy_current`] instead of calling it).
pub fn is_copy_context(value: Value) -> bool {
    descr::native_def(value).is_some_and(|def| core::ptr::eq(def, &COPY_CONTEXT))
}

/// Whether the `contextvars.Context` `context` is entered (`Context.run` raises then).
pub fn is_entered(rt: &Rt, context: Value) -> bool {
    field(rt, context, ENTERED) == Value::TRUE
}

/// `Context.run`'s entry into `context` (not entered, [`run_target`]): returns the context
/// current before, which [`run_exit`] restores.
pub fn run_enter(vm: &mut VmThread, context: Value) -> Value {
    let previous = vm.state(&CURRENT_CONTEXT);
    store(&vm.rt, context, ENTERED, Value::TRUE);
    vm.set_state(&CURRENT_CONTEXT, context);
    previous
}

/// `Context.run`'s exit from the current context back to `previous` ([`run_enter`]'s).
pub fn run_exit(vm: &mut VmThread, previous: Value) {
    let current = vm.state(&CURRENT_CONTEXT);
    if vm.is_registered_exact(current, &CONTEXT_TYPE) {
        store(&vm.rt, current, ENTERED, Value::FALSE);
    }
    vm.set_state(&CURRENT_CONTEXT, previous);
}

/// `PyContextVar_Get` of `var` (an exact `ContextVar`): its value in the current context,
/// else `default` (`Value::MISSING` when absent), else its own default; `None` when there is
/// none. As `ContextVar.get`, without a method call or raising `LookupError`.
pub fn capi_var_get(vm: &mut VmThread, var: Value, default: Value) -> Option<Value> {
    value_of(&mut vm.rt, var, default)
}

/// `PyContext_Enter`: makes `context` (a `Context`) current, remembering the previous one;
/// `RuntimeError` when it is already entered.
pub fn capi_context_enter(vm: &mut VmThread, context: Value) -> PyResult<()> {
    let rt = &mut vm.rt;
    if field(rt, context, ENTERED) == Value::TRUE {
        let text = repr::repr(rt, context)?;
        let text = Gc::<Str>::downcast(text).expect("repr str");
        return Err(rt.raise(
            Exc::RuntimeError,
            format_args!("cannot enter context: {} is already entered", *text),
        ));
    }
    let mut stack = vm.state(&CAPI_PREVIOUS);
    if stack.is_unbound() {
        stack = objects::list::from_slice(&mut vm.rt, &[])?;
        vm.set_state(&CAPI_PREVIOUS, stack);
    }
    let stack = Gc::<objects::list::List>::downcast(stack).expect("context stack list");
    let previous = vm.state(&CURRENT_CONTEXT);
    let saved = if previous.is_unbound() {
        Value::NONE
    } else {
        previous
    };
    objects::list::append(&mut vm.rt, stack, saved)?;
    store(&vm.rt, context, ENTERED, Value::TRUE);
    vm.set_state(&CURRENT_CONTEXT, context);
    Ok(())
}

/// `PyContext_Exit`: restores the context current before the matching
/// [`capi_context_enter`]; `RuntimeError` when `context` was not entered or is not current.
pub fn capi_context_exit(vm: &mut VmThread, context: Value) -> PyResult<()> {
    let rt = &mut vm.rt;
    if field(rt, context, ENTERED) != Value::TRUE {
        let text = repr::repr(rt, context)?;
        let text = Gc::<Str>::downcast(text).expect("repr str");
        return Err(rt.raise(
            Exc::RuntimeError,
            format_args!("cannot exit context: {} has not been entered", *text),
        ));
    }
    if vm.state(&CURRENT_CONTEXT) != context {
        return Err(vm.rt.raise(
            Exc::RuntimeError,
            "cannot exit context: thread state references a different context object",
        ));
    }
    let mut previous = Value::UNBOUND;
    if let Some(stack) = Gc::<objects::list::List>::downcast(vm.state(&CAPI_PREVIOUS))
        && let Some(last) = objects::list::len(stack).checked_sub(1)
    {
        let saved = objects::list::item_at(stack, last).unwrap_or(Value::NONE);
        let index = i64::try_from(last)
            .ok()
            .and_then(Value::int)
            .expect("small index");
        objects::list::delitem(&mut vm.rt, stack, index)?;
        if !saved.is_none() {
            previous = saved;
        }
    }
    vm.set_state(&CURRENT_CONTEXT, previous);
    store(&vm.rt, context, ENTERED, Value::FALSE);
    Ok(())
}

fn check_key(rt: &mut Rt, key: Value) -> PyResult<()> {
    if exact(rt, key, &CONTEXT_VAR_TYPE) {
        return Ok(());
    }
    let text = repr::repr(rt, key)?;
    let text = Gc::<Str>::downcast(text).expect("repr str");
    Err(rt.raise(
        Exc::TypeError,
        format_args!("a ContextVar key was expected, got {}", *text),
    ))
}

fn context_getitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    check_key(rt, key)?;
    find(rt, field(rt, this, ROOT), key).ok_or_else(|| rt.raise(Exc::KeyError, key))
}

fn context_contains(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    check_key(rt, key)?;
    Ok(Value::from_bool(
        find(rt, field(rt, this, ROOT), key).is_some(),
    ))
}

fn context_get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    check_key(rt, args[0])?;
    Ok(find(rt, field(rt, this, ROOT), args[0])
        .unwrap_or_else(|| args.get(1).copied().unwrap_or(Value::NONE)))
}

fn context_len(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, SIZE))
}

fn context_iterator(rt: &mut Rt, this: Value, key: &'static TypeKey) -> PyResult<Value> {
    let root = field(rt, this, ROOT);
    let iterator = allocate(
        rt,
        key,
        &[
            root,
            field(rt, this, SIZE),
            small(usize::from(!root.is_none())),
        ],
    )?;
    if !root.is_none() {
        store(rt, iterator, ITER_NODES, root);
        store(rt, iterator, ITER_INDICES, small(0));
    }
    Ok(iterator)
}

fn context_keys(rt: &mut Rt, this: Value) -> PyResult<Value> {
    context_iterator(rt, this, &KEYS_TYPE)
}

fn context_values(rt: &mut Rt, this: Value) -> PyResult<Value> {
    context_iterator(rt, this, &VALUES_TYPE)
}

fn context_items(rt: &mut Rt, this: Value) -> PyResult<Value> {
    context_iterator(rt, this, &ITEMS_TYPE)
}

const fn iterator_self(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

fn iterator_len(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, ITER_SIZE))
}

fn next_pair(rt: &Rt, this: Value) -> Option<(Value, Value)> {
    let mut depth = field(rt, this, ITER_DEPTH).as_int() as usize;
    while depth != 0 {
        let top = depth - 1;
        let root = field(rt, this, ITER_NODES + top);
        let index = field(rt, this, ITER_INDICES + top).as_int() as usize;
        match kind(rt, root) {
            LEAF => {
                store(rt, this, ITER_DEPTH, small(top));
                return Some((field(rt, root, PAYLOAD), field(rt, root, LEAF_VALUE)));
            }
            COLLISION => {
                let pairs = tuple_value(field(rt, root, PAYLOAD));
                if index < tuple::len(pairs) {
                    store(rt, this, ITER_INDICES + top, small(index + 2));
                    return Some((tuple::item(pairs, index), tuple::item(pairs, index + 1)));
                }
            }
            BRANCH => {
                let children = tuple_value(field(rt, root, PAYLOAD));
                if index < tuple::len(children) {
                    store(rt, this, ITER_INDICES + top, small(index + 1));
                    store(rt, this, ITER_NODES + depth, tuple::item(children, index));
                    store(rt, this, ITER_INDICES + depth, small(0));
                    depth += 1;
                    store(rt, this, ITER_DEPTH, small(depth));
                    continue;
                }
            }
            _ => unreachable!("private HAMT node tag"),
        }
        depth = top;
        store(rt, this, ITER_DEPTH, small(depth));
    }
    None
}

fn iterator_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let Some((key, value)) = next_pair(rt, this) else {
        return Err(rt.raise(Exc::StopIteration, ErrArg::Empty));
    };
    if exact(rt, this, &KEYS_TYPE) {
        Ok(key)
    } else if exact(rt, this, &VALUES_TYPE) {
        Ok(value)
    } else {
        tuple::from_slice(rt, &[key, value])
    }
}

fn context_eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    if !exact(rt, other, &CONTEXT_TYPE) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let left = field(rt, this, ROOT);
    let right = field(rt, other, ROOT);
    if left == right {
        return Ok(Value::TRUE);
    }
    if field(rt, this, SIZE) != field(rt, other, SIZE) {
        return Ok(Value::FALSE);
    }
    // Retain both snapshots while user equality may mutate either Context object.
    Ok(Value::from_bool(equal_nodes(rt, left, right)?))
}

fn equal_entry(rt: &mut Rt, right: Value, key: Value, value: Value) -> PyResult<bool> {
    match find(rt, right, key) {
        Some(other) => compare::eq(rt, value, other),
        None => Ok(false),
    }
}

fn equal_nodes(rt: &mut Rt, left: Value, right: Value) -> PyResult<bool> {
    if left.is_none() {
        return Ok(true);
    }
    // This structural recursion is bounded to eight frames by the 32-bit hash.
    // compare::eq separately guards reentrant Python comparisons.
    match kind(rt, left) {
        LEAF => equal_entry(
            rt,
            right,
            field(rt, left, PAYLOAD),
            field(rt, left, LEAF_VALUE),
        ),
        COLLISION => {
            let pairs = tuple_value(field(rt, left, PAYLOAD));
            for index in (0..tuple::len(pairs)).step_by(2) {
                if !equal_entry(
                    rt,
                    right,
                    tuple::item(pairs, index),
                    tuple::item(pairs, index + 1),
                )? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        BRANCH => {
            let children = tuple_value(field(rt, left, PAYLOAD));
            for index in 0..tuple::len(children) {
                if !equal_nodes(rt, tuple::item(children, index), right)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => unreachable!("private HAMT node tag"),
    }
}

fn context_ne(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let equal = context_eq(rt, this, other)?;
    Ok(if equal == Value::NOT_IMPLEMENTED {
        equal
    } else {
        Value::from_bool(equal == Value::FALSE)
    })
}

const fn unordered(_rt: &mut Rt, _this: Value, _other: Value) -> PyResult<Value> {
    Ok(Value::NOT_IMPLEMENTED)
}

static VAR_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(var_new)),
    MethodDef::getset("name", var_name, readonly),
    MethodDef::method("__hash__", NativeFn::NoArgs(var_hash)),
    MethodDef::method("__repr__", NativeFn::NoArgs(var_repr)),
    MethodDef::method(
        "get",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: var_get,
        },
    )
    .with_trace(trace_var_get),
    MethodDef::method("set", NativeFn::OneArg(var_set)).with_trace(trace_var_set),
    MethodDef::method("reset", NativeFn::OneArg(var_reset)),
    MethodDef::class_method("__class_getitem__", NativeFn::OneArg(generic)),
];
static TOKEN_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(token_new)),
    MethodDef::getter("var", token_var),
    MethodDef::getter("old_value", token_old),
    MethodDef::method("__repr__", NativeFn::NoArgs(token_repr)),
    MethodDef::method("__enter__", NativeFn::NoArgs(token_enter)),
    MethodDef::method(
        "__exit__",
        NativeFn::Positional {
            min: 3,
            max: 3,
            f: token_exit,
        },
    ),
    MethodDef::class_method("__class_getitem__", NativeFn::OneArg(generic)),
    MethodDef::none("__hash__"),
];
/// The index of `run` in [`CONTEXT_METHODS`].
const CONTEXT_RUN: usize = 1;

static CONTEXT_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(context_new)),
    MethodDef::method("run", NativeFn::Keywords(context_run)),
    MethodDef::method("copy", NativeFn::NoArgs(context_copy)),
    MethodDef::method(
        "get",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: context_get,
        },
    ),
    MethodDef::method("keys", NativeFn::NoArgs(context_keys)),
    MethodDef::method("values", NativeFn::NoArgs(context_values)),
    MethodDef::method("items", NativeFn::NoArgs(context_items)),
    MethodDef::method("__iter__", NativeFn::NoArgs(context_keys)),
    MethodDef::method("__len__", NativeFn::NoArgs(context_len)),
    MethodDef::method("__getitem__", NativeFn::OneArg(context_getitem)),
    MethodDef::method("__contains__", NativeFn::OneArg(context_contains)),
    MethodDef::method("__eq__", NativeFn::OneArg(context_eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(context_ne)),
    MethodDef::method("__lt__", NativeFn::OneArg(unordered)),
    MethodDef::method("__le__", NativeFn::OneArg(unordered)),
    MethodDef::method("__gt__", NativeFn::OneArg(unordered)),
    MethodDef::method("__ge__", NativeFn::OneArg(unordered)),
    MethodDef::none("__hash__"),
];
static MISSING_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(forbidden_new)),
    MethodDef::method("__repr__", NativeFn::NoArgs(missing_repr)),
];
static ITER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(forbidden_new)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(iterator_next)),
    MethodDef::method("__len__", NativeFn::NoArgs(iterator_len)),
];
static NODE_METHODS: &[MethodDef] = &[MethodDef::new(NativeFn::Keywords(forbidden_new))];
static COPY_CONTEXT: MethodDef =
    MethodDef::method("copy_context", NativeFn::Keywords(copy_context));

fn ensure_type(
    vm: &mut VmThread,
    key: &'static TypeKey,
    name: &'static str,
    module: &'static str,
    fields: u16,
    methods: &'static [MethodDef],
) -> PyResult<Gc<Type>> {
    if let Some(ty) = vm.registered_type(key) {
        return Ok(ty);
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name,
            module,
            doc: None,
            layout: instance::layout(fields),
            flags: TypeFlags::NONE,
            methods,
        },
        &[],
    )?;
    vm.register_type(key, ty);
    Ok(ty)
}

/// Creates the `_contextvars` native module, retaining canonical types across reimports.
/// [`vm::frame::ContextHooks::target`]: [`run_target`].
fn hook_target(vm: &VmThread, callee: Value) -> Option<Value> {
    run_target(&vm.rt, callee)
}

/// Creates the native `_contextvars` module and installs the context hooks.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    vm.set_context_hooks(vm::frame::ContextHooks {
        target: hook_target,
        enter: run_enter,
        exit: run_exit,
    });
    let context = ensure_type(
        vm,
        &CONTEXT_TYPE,
        "Context",
        "_contextvars",
        3,
        CONTEXT_METHODS,
    )?;
    let var = ensure_type(
        vm,
        &CONTEXT_VAR_TYPE,
        "ContextVar",
        "_contextvars",
        3,
        VAR_METHODS,
    )?;
    let token = ensure_type(vm, &TOKEN_TYPE, "Token", "_contextvars", 4, TOKEN_METHODS)?;
    let missing_type = ensure_type(
        vm,
        &TOKEN_MISSING_TYPE,
        "MISSING",
        "Token",
        0,
        MISSING_METHODS,
    )?;
    ensure_type(
        vm,
        &HAMT_NODE_TYPE,
        "_HamtNode",
        "_contextvars",
        4,
        NODE_METHODS,
    )?;
    for (key, name) in [
        (&KEYS_TYPE, "keys"),
        (&VALUES_TYPE, "values"),
        (&ITEMS_TYPE, "items"),
    ] {
        ensure_type(vm, key, name, "builtins", ITER_FIELDS, ITER_METHODS)?;
    }
    let mut missing = vm.state(&TOKEN_MISSING);
    if missing.is_unbound() {
        missing = instance::new(&mut vm.rt, missing_type)?;
        vm.set_state(&TOKEN_MISSING, missing);
    }
    let namespace = Gc::<Dict>::exact(token.dict.get()).expect("Token namespace");
    let name = intern::intern_static(&mut vm.rt, "MISSING")?;
    dict::setitem(&mut vm.rt, namespace, name, missing)?;
    let name = intern::intern_static(&mut vm.rt, "_contextvars")?;
    let module = vm::module::new(&mut vm.rt, name)?;
    let module = module.value(&vm.rt);
    for (name, ty) in [("Context", context), ("ContextVar", var), ("Token", token)] {
        let value = ty.value(&vm.rt);
        module::add(vm, module, name, value)?;
    }
    let doc = string::from_str(&mut vm.rt, "Context Variables")?;
    module::add(vm, module, "__doc__", doc)?;
    let function = descr::new_native_function(&mut vm.rt, &COPY_CONTEXT, module)?;
    module::add(vm, module, "copy_context", function)?;
    Ok(module)
}
