//! `row.c`: `sqlite3.Row`, a row with access by index and case-insensitive column name.

use core::cell::Cell;

use abi::Value;
use objects::string::Str;
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, RichOp, Rt, Type, TypeFlags, compare, container,
    hashing, int, list, native, number, string, tuple,
};

use super::docs;
use super::{CURSOR_TYPE, ROW_TYPE, bad_argument, cursor, instance_of};

/// `pysqlite_Row`.
struct Row {
    /// The values (a tuple).
    data: Cell<Value>,
    /// The cursor's `description` when the row was made.
    description: Cell<Value>,
}

// SAFETY: both edges are traced; nothing to release.
unsafe impl native::NativeObject for Row {
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.data.get());
        tracer.value(self.description.get());
    }
}

fn row(value: &Value) -> &Row {
    native::get::<Row>(value).expect("method descriptor validates the receiver")
}

/// `Row(cursor, data, /)`.
fn new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    if keywords > 0 {
        return Err(rt.raise(Exc::TypeError, "Row() takes no keyword arguments"));
    }
    if args.len() != 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("Row expected 2 arguments, got {}", args.len()),
        ));
    }
    let (cursor_value, data) = (args[0], args[1]);
    if !instance_of(rt, cursor_value, &CURSOR_TYPE) {
        return Err(bad_argument(
            rt,
            "Row",
            "argument 1",
            "sqlite3.Cursor",
            cursor_value,
        ));
    }
    if !rt.has_type_flags(data, TypeFlags::TUPLE_SUBCLASS) {
        return Err(bad_argument(rt, "Row", "argument 2", "tuple", data));
    }
    let description = cursor::description_of(cursor_value);
    let class = Gc::<Type>::downcast(class).expect("constructor receives its class");
    native::alloc(
        rt,
        class,
        Row {
            data: Cell::new(data),
            description: Cell::new(description),
        },
    )
}

/// The tuple of `data`, read as `PyTuple_GET_*` does (a tuple subclass included).
fn data_tuple(value: Value) -> Gc<tuple::Tuple> {
    Gc::<tuple::Tuple>::downcast(value).expect("Row data is a tuple")
}

/// `PyTuple_GetItem(data, index)`.
fn item(rt: &mut Rt, data: Value, index: isize) -> PyResult<Value> {
    let data = data_tuple(data);
    usize::try_from(index)
        .ok()
        .filter(|&index| index < tuple::len(data))
        .map(|index| tuple::item(data, index))
        .ok_or_else(|| rt.raise(Exc::IndexError, "tuple index out of range"))
}

/// The column name of description entry `index`.
fn column_name(description: Value, index: usize) -> Value {
    let entry = tuple::item(data_tuple(description), index);
    tuple::item(data_tuple(entry), 0)
}

/// `equal_ignore_case`: equal, or both ASCII `str` equal ignoring ASCII case.
fn equal_ignore_case(rt: &mut Rt, left: Value, right: Value) -> PyResult<bool> {
    if compare::compare_bool(rt, left, right, RichOp::Eq)? {
        return Ok(true);
    }
    let (Some(left), Some(right)) = (Gc::<Str>::downcast(left), Gc::<Str>::downcast(right)) else {
        return Ok(false);
    };
    if !string::is_ascii(left) || !string::is_ascii(right) {
        return Ok(false);
    }
    Ok(string::len(left) == string::len(right)
        && string::code_points(left)
            .zip(string::code_points(right))
            .all(|(a, b)| (a as u8).eq_ignore_ascii_case(&(b as u8))))
}

/// `Row.__getitem__` (`pysqlite_row_subscript`).
fn subscript(rt: &mut Rt, this: Value, index: Value) -> PyResult<Value> {
    let data = row(&this).data.get();
    if rt.has_type_flags(index, TypeFlags::INT_SUBCLASS) {
        let mut position = number::index_isize(rt, index, Some(Exc::IndexError))?;
        if position < 0 {
            position += tuple::len(data_tuple(data)) as isize;
        }
        return item(rt, data, position);
    }
    if rt.has_type_flags(index, TypeFlags::STR_SUBCLASS) {
        let description = row(&this).description.get();
        if description.is_none() {
            let shown = objects::repr::repr(rt, index)?;
            let shown = Gc::<Str>::downcast(shown).expect("repr is a str");
            return Err(rt.raise(Exc::IndexError, format!("No item with key {}", *shown)));
        }
        for position in 0..tuple::len(data_tuple(description)) {
            let name = column_name(description, position);
            if equal_ignore_case(rt, index, name)? {
                return item(rt, data, position as isize);
            }
        }
        return Err(rt.raise(Exc::IndexError, "No item with that key"));
    }
    if Gc::<objects::slice::Slice>::downcast(index).is_some() {
        return container::getitem(rt, data, index);
    }
    Err(rt.raise(Exc::IndexError, "Index must be int or string"))
}

/// `Row.__len__`.
fn length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(rt, tuple::len(data_tuple(row(&this).data.get())) as i64)
}

/// `Row.keys()`.
fn keys(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let result = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::downcast(result).expect("list");
    let description = row(&this).description.get();
    if description.is_none() {
        return Ok(result);
    }
    for position in 0..tuple::len(data_tuple(description)) {
        let name = column_name(description, position);
        list::append(rt, items, name)?;
    }
    Ok(result)
}

/// `Row.__iter__`: iterates the data.
fn iterate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    container::iter(rt, row(&this).data.get())
}

/// `Row.__hash__`: `hash(description) ^ hash(data)`.
fn hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let description = hashing::hash(rt, row(&this).description.get())?;
    let data = hashing::hash(rt, row(&this).data.get())?;
    let mut combined = description ^ data;
    if combined == -1 {
        combined = -2;
    }
    int::from_i64(rt, combined)
}

/// `pysqlite_row_richcompare`.
fn richcompare(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    if !matches!(op, RichOp::Eq | RichOp::Ne) || !instance_of(rt, other, &ROW_TYPE) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let (left, right) = (row(&this), row(&other));
    let (left_data, right_data) = (left.data.get(), right.data.get());
    if compare::compare_bool(
        rt,
        left.description.get(),
        right.description.get(),
        RichOp::Eq,
    )? {
        return compare::rich_compare(rt, left_data, right_data, op);
    }
    Ok(Value::from_bool(op != RichOp::Eq))
}

macro_rules! comparison {
    ($name:ident, $op:expr) => {
        fn $name(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
            richcompare(rt, this, other, $op)
        }
    };
}

comparison!(eq, RichOp::Eq);
comparison!(ne, RichOp::Ne);
comparison!(lt, RichOp::Lt);
comparison!(le, RichOp::Le);
comparison!(gt, RichOp::Gt);
comparison!(ge, RichOp::Ge);

/// The namespace of `Row`.
pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method("keys", NativeFn::NoArgs(keys)).with_doc(docs::ROW_KEYS),
    MethodDef::method("__len__", NativeFn::NoArgs(length)),
    MethodDef::method("__getitem__", NativeFn::OneArg(subscript)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterate)),
    MethodDef::method("__hash__", NativeFn::NoArgs(hash)),
    MethodDef::method("__eq__", NativeFn::OneArg(eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(ne)),
    MethodDef::method("__lt__", NativeFn::OneArg(lt)),
    MethodDef::method("__le__", NativeFn::OneArg(le)),
    MethodDef::method("__gt__", NativeFn::OneArg(gt)),
    MethodDef::method("__ge__", NativeFn::OneArg(ge)),
];
