//! CPython's native `_operator` interface. `operator.py` supplies the public
//! module's dunder aliases; this module intentionally keeps the native namespace.
//!
//! Arithmetic, comparisons and sequence operations use the shared object
//! protocols. Lookup callables keep all Python state in traced instance fields.

use abi::Value;
use objects::{
    BinOp, Exc, Gc, LeafArg, MethodDef, NativeFn, PyResult, RichOp, Rt, SigEffects, UnaryOp,
    buffer, bytes, compare, container, int, number, string, tuple,
};
use vm::VmThread;

mod callables;
pub use callables::{ATTRGETTER_TYPE, ITEMGETTER_TYPE, METHODCALLER_TYPE};

const fn boolean(value: bool) -> Value {
    if value { Value::TRUE } else { Value::FALSE }
}

fn keyword_count(names: Value) -> usize {
    Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len)
}

fn no_keywords(rt: &mut Rt, name: &str, names: Value) -> PyResult<()> {
    if keyword_count(names) != 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}() takes no keyword arguments"),
        ));
    }
    Ok(())
}

fn arity(rt: &mut Rt, name: &str, given: usize, min: usize, max: usize) -> PyResult<()> {
    if given >= min && given <= max {
        return Ok(());
    }
    let (bound, count) = if min == max {
        ("", min)
    } else if given < min {
        ("at least ", min)
    } else {
        ("at most ", max)
    };
    let plural = if count == 1 { "" } else { "s" };
    Err(rt.raise(
        Exc::TypeError,
        format!("{name} expected {bound}{count} argument{plural}, got {given}"),
    ))
}

fn arguments(
    rt: &mut Rt,
    name: &str,
    args: &[Value],
    names: Value,
    min: usize,
    max: usize,
) -> PyResult<()> {
    if keyword_count(names) != 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("_operator.{name}() takes no keyword arguments"),
        ));
    }
    if min == 1 && max == 1 {
        if args.len() != 1 {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "_operator.{name}() takes exactly one argument ({} given)",
                    args.len()
                ),
            ));
        }
        return Ok(());
    }
    arity(rt, name, args.len(), min, max)
}

macro_rules! unary {
    ($name:ident, $op:ident) => {
        fn $name(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
            arguments(rt, stringify!($name), args, names, 1, 1)?;
            number::unary_op(rt, UnaryOp::$op, args[0])
        }
    };
}
macro_rules! binary {
    ($name:ident, $op:ident) => {
        fn $name(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
            arguments(rt, stringify!($name), args, names, 2, 2)?;
            number::binary_op(rt, BinOp::$op, args[0], args[1])
        }
    };
}
macro_rules! inplace {
    ($name:ident, $op:ident) => {
        fn $name(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
            arguments(rt, stringify!($name), args, names, 2, 2)?;
            number::inplace_op(rt, BinOp::$op, args[0], args[1])
        }
    };
}
macro_rules! comparison {
    ($name:ident, $op:ident) => {
        fn $name(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
            arguments(rt, stringify!($name), args, names, 2, 2)?;
            compare::rich_compare(rt, args[0], args[1], RichOp::$op)
        }
    };
}
unary!(abs, Abs);
unary!(neg, Neg);
unary!(pos, Pos);
unary!(inv, Invert);
unary!(invert, Invert);
binary!(add, Add);
binary!(sub, Sub);
binary!(mul, Mul);
binary!(matmul, MatMul);
binary!(truediv, TrueDiv);
binary!(floordiv, FloorDiv);
fn mod_(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    arguments(rt, "mod", args, names, 2, 2)?;
    number::binary_op(rt, BinOp::Mod, args[0], args[1])
}
binary!(pow, Pow);
binary!(lshift, LShift);
binary!(rshift, RShift);
binary!(and_, And);
binary!(xor, Xor);
binary!(or_, Or);
inplace!(iadd, Add);
inplace!(isub, Sub);
inplace!(imul, Mul);
inplace!(imatmul, MatMul);
inplace!(itruediv, TrueDiv);
inplace!(ifloordiv, FloorDiv);
inplace!(imod, Mod);
inplace!(ipow, Pow);
inplace!(ilshift, LShift);
inplace!(irshift, RShift);
inplace!(iand, And);
inplace!(ixor, Xor);
inplace!(ior, Or);
comparison!(lt, Lt);
comparison!(le, Le);
comparison!(eq, Eq);
comparison!(ne, Ne);
comparison!(gt, Gt);
comparison!(ge, Ge);

fn truth(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    arguments(rt, "truth", args, names, 1, 1)?;
    number::truthy(rt, args[0]).map(boolean)
}
fn not_(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    arguments(rt, "not_", args, names, 1, 1)?;
    number::truthy(rt, args[0]).map(|value| boolean(!value))
}
fn index(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    arguments(rt, "index", args, names, 1, 1)?;
    number::index(rt, args[0])
}
fn is_(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    arguments(rt, "is_", args, names, 2, 2)?;
    Ok(boolean(args[0] == args[1]))
}
fn is_not(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    arguments(rt, "is_not", args, names, 2, 2)?;
    Ok(boolean(args[0] != args[1]))
}
fn is_none(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    arguments(rt, "is_none", args, names, 1, 1)?;
    Ok(boolean(args[0].is_none()))
}
fn is_not_none(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    arguments(rt, "is_not_none", args, names, 1, 1)?;
    Ok(boolean(!args[0].is_none()))
}
fn contains(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    arguments(rt, "contains", args, names, 2, 2)?;
    container::contains(rt, args[0], args[1]).map(boolean)
}
fn getitem(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    arguments(rt, "getitem", args, names, 2, 2)?;
    container::getitem(rt, args[0], args[1])
}
fn setitem(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    arguments(rt, "setitem", args, names, 3, 3)?;
    container::setitem(rt, args[0], args[1], args[2])?;
    Ok(Value::NONE)
}
fn delitem(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    arguments(rt, "delitem", args, names, 2, 2)?;
    container::delitem(rt, args[0], args[1])?;
    Ok(Value::NONE)
}
fn concat(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    arguments(rt, "concat", args, names, 2, 2)?;
    number::sequence_concat(rt, args[0], args[1])
}
fn iconcat(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    arguments(rt, "iconcat", args, names, 2, 2)?;
    number::sequence_inplace_concat(rt, args[0], args[1])
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchMode {
    Count,
    Index,
}

fn search(rt: &mut Rt, source: Value, target: Value, mode: SearchMode) -> PyResult<Value> {
    let iterator = match container::iter(rt, source) {
        Ok(iterator) => iterator,
        Err(_) if rt.catch(Exc::TypeError) => {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument of type '{}' is not iterable",
                    rt.type_name(source)
                ),
            ));
        }
        Err(error) => return Err(error),
    };
    let mut index = 0_isize;
    let mut count = 0_isize;
    let mut overflow = false;
    while let Some(item) = container::next(rt, iterator)? {
        if compare::eq(rt, item, target)? {
            if mode == SearchMode::Index {
                if overflow {
                    return Err(rt.raise(Exc::OverflowError, "index exceeds C integer size"));
                }
                return int::from_i64(rt, index as i64);
            }
            count = count
                .checked_add(1)
                .ok_or_else(|| rt.raise(Exc::OverflowError, "count exceeds C integer size"))?;
        }
        if mode == SearchMode::Index {
            if let Some(next) = index.checked_add(1) {
                index = next;
            } else {
                overflow = true;
            }
        }
    }
    if mode == SearchMode::Count {
        int::from_i64(rt, count as i64)
    } else {
        Err(rt.raise(Exc::ValueError, "sequence.index(x): x not in sequence"))
    }
}
fn count_of(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    arguments(rt, "countOf", args, names, 2, 2)?;
    search(rt, args[0], args[1], SearchMode::Count)
}
fn index_of(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    arguments(rt, "indexOf", args, names, 2, 2)?;
    search(rt, args[0], args[1], SearchMode::Index)
}

fn ssize(rt: &mut Rt, value: Value) -> PyResult<isize> {
    let value = number::index(rt, value)?;
    int::to_i64(value)
        .map(|value| value as isize)
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C ssize_t",
            )
        })
}
fn length_hint(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    arguments(rt, "length_hint", args, names, 1, 2)?;
    let default = match args.get(1) {
        Some(&value) => ssize(rt, value)?,
        None => 0,
    };
    let length = container::length_hint(rt, args[0], default)?;
    int::from_i64(rt, length as i64)
}
fn call_fn(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let positional = args.len() - keyword_count(names);
    arity(rt, "call", positional, 1, usize::MAX)?;
    rt.call_kw(args[0], &args[1..], names)
}

// Volatile accumulation mirrors CPython's _tscmp: the loop count depends on
// the right operand's length, never on the first differing byte.
fn digest_equal(a: &[u8], b: &[u8]) -> bool {
    let (left, mut difference) = if a.len() == b.len() {
        (a, 0_u8)
    } else {
        (b, 1_u8)
    };
    for (&a, &b) in left.iter().zip(b) {
        // SAFETY: difference is a live stack byte. Volatile access prevents the
        // optimizer from replacing the full scan with early-exit equality.
        unsafe {
            let old = core::ptr::read_volatile(&raw const difference);
            core::ptr::write_volatile(&raw mut difference, old | (a ^ b));
        }
    }
    // SAFETY: the stack byte remains initialized and live.
    unsafe { core::ptr::read_volatile(&raw const difference) == 0 }
}
fn digest_buffer(rt: &mut Rt, value: Value) -> PyResult<Vec<u8>> {
    let mut view = buffer::get(rt, value, buffer::BufferFlags::SIMPLE)?;
    if view.ndim() > 1 {
        drop(view);
        return Err(rt.raise(Exc::BufferError, "Buffer must be single dimension"));
    }
    view.to_vec()
}
fn compare_digest(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    arguments(rt, "_compare_digest", args, names, 2, 2)?;
    Ok(boolean(digests_equal(rt, args[0], args[1])?))
}

/// The exact `bytes` object `value`, whose storage the comparison can read in place.
fn exact_bytes(rt: &Rt, value: Value) -> Option<Gc<bytes::Bytes>> {
    (bytes::exact_type(rt, value) == Some(objects::BuiltinType::Bytes))
        .then(|| Gc::<bytes::Bytes>::downcast(value))
        .flatten()
}

/// CPython's `_operator._compare_digest` and `_hashlib.compare_digest`: two ASCII strings or
/// two bytes-like objects compared in time that depends only on the second one's length.
/// Exact `bytes` and one-byte strings are read in place.
///
/// # Errors
/// `TypeError` for non-ASCII strings or operands without the buffer protocol,
/// `BufferError` for a multi-dimensional buffer.
pub(crate) fn digests_equal(rt: &mut Rt, a: Value, b: Value) -> PyResult<bool> {
    if let (Some(left), Some(right)) = (exact_bytes(rt, a), exact_bytes(rt, b)) {
        return Ok(digest_equal(bytes::as_bytes(&left), bytes::as_bytes(&right)));
    }
    if let (Some(a), Some(b)) = (
        Gc::<string::Str>::downcast(a),
        Gc::<string::Str>::downcast(b),
    ) {
        if !string::is_ascii(a) || !string::is_ascii(b) {
            return Err(rt.raise(
                Exc::TypeError,
                "comparing strings with non-ASCII characters is not supported",
            ));
        }
        if let (Some(left), Some(right)) = (string::narrow_units(&a), string::narrow_units(&b)) {
            return Ok(digest_equal(left, right));
        }
        // A wider backing still holds only ASCII: compare code points without allocating.
        let (left, mut difference) = if string::len(a) == string::len(b) {
            (a, 0_u8)
        } else {
            (b, 1_u8)
        };
        for (a, b) in string::code_points(left).zip(string::code_points(b)) {
            // SAFETY: difference is an initialized live stack byte; see digest_equal.
            unsafe {
                let old = core::ptr::read_volatile(&raw const difference);
                core::ptr::write_volatile(&raw mut difference, old | ((a ^ b) as u8));
            }
        }
        // SAFETY: difference remains initialized and live.
        return Ok(unsafe { core::ptr::read_volatile(&raw const difference) == 0 });
    }
    if rt.type_of(a).buffer_ops().is_none() && rt.type_of(b).buffer_ops().is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "unsupported operand types(s) or combination of types: '{}' and '{}'",
                rt.type_name(a)
                    .to_string()
                    .chars()
                    .take(100)
                    .collect::<String>(),
                rt.type_name(b)
                    .to_string()
                    .chars()
                    .take(100)
                    .collect::<String>(),
            ),
        ));
    }
    let a = digest_buffer(rt, a)?;
    let b = digest_buffer(rt, b)?;
    Ok(digest_equal(&a, &b))
}

/// Creates `_operator` and registers its three immutable callable types.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_operator")?;
    let doc = string::from_str(
        &mut vm.rt,
        "Operator interface.\n\nThis module exports a set of functions implemented in C corresponding\nto the intrinsic operators of Python.  For example, operator.add(x, y)\nis equivalent to the expression x+y.  The function names are those\nused for special methods; variants without leading and trailing\n'__' are also provided for convenience.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for definition in FUNCTIONS {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    callables::install(vm, module)?;
    Ok(module)
}

// Leaf declarations (`MethodDef::as_leaf_when`, ADR 0223). On immediate `int`s and `float`s
// the arithmetic, bitwise, comparison and truth functions take the numeric types' native
// paths (no dunder of another type, no `__bool__`) and raise lazily; a result may be a new
// `int` or `complex`. Identity tests never run Python; `_compare_digest` reads an exact
// `str`'s or `bytes`' data. Containers and other operands keep the generic call.

/// What the leaves may do: allocate a result, raise.
const LEAF_EFFECTS: SigEffects = SigEffects::ALLOCATES.union(SigEffects::THROWS);
/// One number.
const NUMBER: &[LeafArg] = &[LeafArg::Number];
/// Two numbers.
const NUMBERS: &[LeafArg] = &[LeafArg::Number, LeafArg::Number];
/// Anything: identity tests.
const ANY: &[LeafArg] = &[LeafArg::Any, LeafArg::Any];

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("_compare_digest", NativeFn::Keywords(compare_digest))
        .as_leaf_when(LEAF_EFFECTS, &[LeafArg::StrOrBytes, LeafArg::StrOrBytes]),
    MethodDef::method("abs", NativeFn::Keywords(abs)).as_leaf_when(LEAF_EFFECTS, NUMBER),
    MethodDef::method("add", NativeFn::Keywords(add)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("and_", NativeFn::Keywords(and_)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("call", NativeFn::Keywords(call_fn)),
    MethodDef::method("concat", NativeFn::Keywords(concat)),
    MethodDef::method("contains", NativeFn::Keywords(contains)),
    MethodDef::method("countOf", NativeFn::Keywords(count_of)),
    MethodDef::method("delitem", NativeFn::Keywords(delitem)),
    MethodDef::method("eq", NativeFn::Keywords(eq)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("floordiv", NativeFn::Keywords(floordiv)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("ge", NativeFn::Keywords(ge)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("getitem", NativeFn::Keywords(getitem)),
    MethodDef::method("gt", NativeFn::Keywords(gt)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("iadd", NativeFn::Keywords(iadd)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("iand", NativeFn::Keywords(iand)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("iconcat", NativeFn::Keywords(iconcat)),
    MethodDef::method("ifloordiv", NativeFn::Keywords(ifloordiv)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("ilshift", NativeFn::Keywords(ilshift)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("imatmul", NativeFn::Keywords(imatmul)),
    MethodDef::method("imod", NativeFn::Keywords(imod)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("imul", NativeFn::Keywords(imul)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("index", NativeFn::Keywords(index)).as_leaf_when(LEAF_EFFECTS, NUMBER),
    MethodDef::method("indexOf", NativeFn::Keywords(index_of)),
    MethodDef::method("inv", NativeFn::Keywords(inv)).as_leaf_when(LEAF_EFFECTS, NUMBER),
    MethodDef::method("invert", NativeFn::Keywords(invert)).as_leaf_when(LEAF_EFFECTS, NUMBER),
    MethodDef::method("ior", NativeFn::Keywords(ior)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("ipow", NativeFn::Keywords(ipow)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("irshift", NativeFn::Keywords(irshift)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("is_", NativeFn::Keywords(is_)).as_leaf_when(LEAF_EFFECTS, ANY),
    MethodDef::method("is_none", NativeFn::Keywords(is_none)).as_leaf_when(LEAF_EFFECTS, &[LeafArg::Any]),
    MethodDef::method("is_not", NativeFn::Keywords(is_not)).as_leaf_when(LEAF_EFFECTS, ANY),
    MethodDef::method("is_not_none", NativeFn::Keywords(is_not_none)).as_leaf_when(LEAF_EFFECTS, &[LeafArg::Any]),
    MethodDef::method("isub", NativeFn::Keywords(isub)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("itruediv", NativeFn::Keywords(itruediv)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("ixor", NativeFn::Keywords(ixor)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("le", NativeFn::Keywords(le)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("length_hint", NativeFn::Keywords(length_hint)),
    MethodDef::method("lshift", NativeFn::Keywords(lshift)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("lt", NativeFn::Keywords(lt)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("matmul", NativeFn::Keywords(matmul)),
    MethodDef::method("mod", NativeFn::Keywords(mod_)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("mul", NativeFn::Keywords(mul)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("ne", NativeFn::Keywords(ne)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("neg", NativeFn::Keywords(neg)).as_leaf_when(LEAF_EFFECTS, NUMBER),
    MethodDef::method("not_", NativeFn::Keywords(not_)).as_leaf_when(LEAF_EFFECTS, NUMBER),
    MethodDef::method("or_", NativeFn::Keywords(or_)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("pos", NativeFn::Keywords(pos)).as_leaf_when(LEAF_EFFECTS, NUMBER),
    MethodDef::method("pow", NativeFn::Keywords(pow)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("rshift", NativeFn::Keywords(rshift)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("setitem", NativeFn::Keywords(setitem)),
    MethodDef::method("sub", NativeFn::Keywords(sub)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("truediv", NativeFn::Keywords(truediv)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
    MethodDef::method("truth", NativeFn::Keywords(truth)).as_leaf_when(LEAF_EFFECTS, NUMBER),
    MethodDef::method("xor", NativeFn::Keywords(xor)).as_leaf_when(LEAF_EFFECTS, NUMBERS),
];
