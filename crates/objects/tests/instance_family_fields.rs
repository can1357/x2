//! Compiled code locates the trailing fields (`__slots__`, `__dict__`) of builtin subclass
//! instances from the object alone ([`instance::fields_at`], [`instance::KNOWN_FIELDS`]); the
//! formulas must find the fields the runtime's family dispatch finds, in every representation.

mod support;

use abi::Value;
use objects::dict::Dict;
use objects::instance::{self, FieldsAt};
use objects::{BuiltinType, Gc, PyResult, Rt, Type, dict, string, tuple, typeops};

fn subclass(rt: &mut Rt, base: BuiltinType, slots: bool) -> PyResult<Gc<Type>> {
    let namespace = dict::new(rt)?;
    if slots {
        let key = string::from_str(rt, "__slots__")?;
        let a = string::from_str(rt, "a")?;
        let b = string::from_str(rt, "b")?;
        let names = tuple::from_slice(rt, &[a, b])?;
        dict::setitem(rt, Gc::<Dict>::downcast(namespace).expect("dict"), key, names)?;
    }
    let name = string::from_str(rt, "Sub")?;
    let base = rt.ty(base).value(rt);
    let bases = tuple::from_slice(rt, &[base])?;
    let metaclass = rt.ty(BuiltinType::Type);
    let class = typeops::call_type(rt, metaclass, &[name, bases, namespace], Value::NONE)?;
    Ok(Gc::<Type>::downcast(class).expect("class"))
}

/// The offset `at` gives for `obj`, when its pin holds there.
fn evaluate(obj: Value, at: FieldsAt) -> Option<usize> {
    let base = objects::object_of(obj).expect("heap object").as_ptr().cast::<u8>();
    // SAFETY: the words the formulas name lie inside the live object's content.
    unsafe {
        if let Some(pin) = at.pin {
            let word = if pin.wide {
                base.add(pin.offset).cast::<u64>().read()
            } else {
                u64::from(base.add(pin.offset).cast::<u32>().read())
            };
            if word & pin.mask != pin.value {
                return None;
            }
        }
        let count = at.count.map_or(0, |count| {
            if count.wide {
                base.add(count.offset).cast::<usize>().read()
            } else {
                base.add(count.offset).cast::<u32>().read() as usize
            }
        });
        Some(at.offset(count))
    }
}

fn check(rt: &mut Rt, obj: Value, what: &str, known: bool) {
    let fields = instance::trailing_fields(rt.type_of(obj).layout()) as u32;
    assert!(fields > 0, "{what}: no trailing fields");
    let at = instance::fields_at(obj).unwrap_or_else(|| panic!("{what}: no formula"));
    let offset = evaluate(obj, at).unwrap_or_else(|| panic!("{what}: its own pin fails"));
    // SAFETY: a heap value's header.
    let kind = unsafe { objects::object_of(obj).expect("heap object").as_ref() }.kind();
    let table: Vec<usize> = instance::KNOWN_FIELDS
        .iter()
        .filter(|&&(family, _)| family == kind)
        .filter_map(|&(_, formula)| evaluate(obj, formula))
        .collect();
    if known {
        assert_eq!(table.first(), Some(&offset), "{what}: the baseline table disagrees");
    } else {
        assert!(table.is_empty(), "{what}: a baseline formula claims an unusual representation");
    }
    for field in 0..fields {
        let saved = instance::field(rt, obj, field);
        let marker = Value::int(1000 + i64::from(field)).expect("small int");
        instance::set_field(rt, obj, field, marker);
        assert_eq!(instance::family_field(obj, field), Some(marker), "{what}: field {field}");
        let base = objects::object_of(obj).expect("heap object").as_ptr().cast::<u8>();
        // SAFETY: the formula located the live object's trailing fields.
        let raw = unsafe { base.add(offset + 8 * field as usize).cast::<Value>().read() };
        assert_eq!(raw, marker, "{what}: field {field} at the formula's offset");
        instance::set_field(rt, obj, field, saved);
    }
    assert_eq!(instance::family_field(obj, fields), None, "{what}: a field past the type's");
}

#[test]
fn builtin_subclass_fields_lie_where_the_formulas_say() {
    let mut runtime = support::Runtime::new();
    let rt: &mut Rt = &mut runtime;
    let small = |rt: &mut Rt, values: &[i64]| {
        let items: Vec<Value> = values.iter().map(|&v| Value::int(v).expect("small int")).collect();
        tuple::from_slice(rt, &items).expect("tuple")
    };
    let items = small(rt, &[1, 2, 3, 4, 5]);
    let none = small(rt, &[]);
    let texts = ["", "abc", "caf\u{e9}", "\u{20ac}uro", "\u{1f600} smile"].map(|text| string::from_str(rt, text).expect("str"));
    let big = string::from_str(rt, &"9".repeat(40)).expect("str");
    let cases: Vec<(BuiltinType, Vec<Value>, &str, bool)> = vec![
        (BuiltinType::Dict, vec![], "dict", true),
        (BuiltinType::Int, vec![Value::int(7).expect("int")], "int", true),
        (BuiltinType::Int, vec![big], "big int", false),
        (BuiltinType::List, vec![items], "list", true),
        (BuiltinType::List, vec![none], "empty list", true),
        (BuiltinType::Tuple, vec![items], "tuple", true),
        (BuiltinType::Tuple, vec![none], "empty tuple", true),
        (BuiltinType::Bytes, vec![items], "bytes", true),
        (BuiltinType::Bytes, vec![none], "empty bytes", true),
        (BuiltinType::ByteArray, vec![items], "bytearray", true),
        (BuiltinType::Set, vec![items], "set", true),
        (BuiltinType::FrozenSet, vec![items], "frozenset", true),
        (BuiltinType::BaseException, vec![texts[1], texts[2]], "exception", true),
        (BuiltinType::Str, vec![texts[0]], "empty str", true),
        (BuiltinType::Str, vec![texts[1]], "ascii str", true),
        (BuiltinType::Str, vec![texts[2]], "latin-1 str", true),
        (BuiltinType::Str, vec![texts[3]], "two-byte str", true),
        (BuiltinType::Str, vec![texts[4]], "four-byte str", true),
    ];
    for (base, args, what, known) in cases {
        // `int` and `bytes` subclasses take no nonempty `__slots__` (CPython's `TypeError:
        // arbitrary __slots__ not supported`): only their `__dict__` field.
        let slotted = !matches!(base, BuiltinType::Int | BuiltinType::Bytes);
        for slots in [false, true].into_iter().filter(|&slots| slotted || !slots) {
            let class = subclass(rt, base, slots).expect("subclass");
            let obj = typeops::call_type(rt, class, &args, Value::NONE).expect("instance");
            check(rt, obj, &format!("{what} (slots: {slots})"), known);
        }
    }
}
