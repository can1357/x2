//! Tests core string behavior.

mod support;

use abi::Value;
use objects::{BuiltinType, Gc, HeapObject, MethodDef, NativeFn, PyResult, Rt, Type};
use objects::{call, container, descr, dict, intern, repr, slice, string, tuple, typeops};
use string::Str;

fn text(rt: &mut Rt, value: &str) -> Value {
    string::from_str(rt, value).expect("string allocation")
}

/// The allocation of an inline string: the fixed fields, the units and terminator, and for a
/// four-byte string its 16-byte `UTF-16` index at the next 8-byte boundary.
const fn inline_size(length: usize, width: usize) -> usize {
    let units = (length + 1) * width;
    size_of::<Str>() + if width == 4 { units.next_multiple_of(8) + 16 } else { units }
}

fn method(rt: &mut Rt, this: Value, name: &str, args: &[Value]) -> PyResult<Value> {
    let name = text(rt, name);
    let method = objects::attribute::getattr(rt, this, name)?;
    call::call(rt, method, args, Value::NONE)
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "Native callbacks use the fallible object-call ABI."
)]
fn return_bound_after_collection(rt: &mut Rt, bound: Value) -> PyResult<Value> {
    rt.collect();
    Ok(bound)
}
static CUSTOM_STR: MethodDef =
    MethodDef::method("__str__", NativeFn::NoArgs(return_bound_after_collection));

#[test]
fn raw_buffer_hash_matches_bytes_and_cpython() {
    let mut runtime = support::Runtime::new();
    runtime.shared_mut().hash_key = [0, 0];
    for (data, expected) in [
        (&b""[..], 0),
        (&b"abc"[..], -4_594_863_902_769_663_758),
        (&b"\0\xff"[..], -2_713_640_983_873_221_217),
        (&b"abcdefgh"[..], 4_574_395_652_268_504_554),
    ] {
        let bytes = objects::bytes::from_bytes(&mut runtime, data).expect("bytes");
        let raw_hash = objects::hashing::hash_bytes(&runtime, data);
        assert_eq!(raw_hash, expected);
        assert_eq!(
            objects::hashing::hash(&mut runtime, bytes).expect("bytes hash"),
            raw_hash
        );
    }
}

#[test]
fn repeated_concat_allocates_linearly_and_preserves_published_prefixes() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 8, |rt, slots| {
        let string = |value| Gc::<Str>::exact(value).expect("exact str");
        slots.set(0, text(rt, "abc"));
        slots.set(1, text(rt, "\0XYZ"));
        slots.set(2, rt.shared().consts.empty_str);
        let before = rt.heap().stats().bytes_allocated;
        for i in 0..640 {
            slots.set(
                2,
                string::concat(rt, string(slots[2]), string(slots[i & 1])).expect("append"),
            );
            if i == 31 {
                slots.set(3, slots[2]);
                string::hash(rt, string(slots[3]));
            } else if i == 32 {
                slots.set(6, slots[2]);
            }
        }
        // Fixed-size snapshots plus geometrically larger buffers, not a copy of every
        // growing prefix. The inline-copy baseline allocates over 700 KiB here.
        assert!(rt.heap().stats().bytes_allocated - before < 256 * 1024);
        let snapshot = "abc\0XYZ".repeat(16);
        let original = string(slots[3]);
        assert!(!original.has_inline_units());
        let hash = string::cached_hash(original).expect("snapshot was hashed before extension");
        // Fork at the old length without overwriting the next snapshot's "abc".
        slots.set(
            7,
            string::concat(rt, original, string(slots[1])).expect("same-width branch"),
        );
        // Widen two other branches to UCS-2, then just one to UCS-4.
        slots.set(0, text(rt, "Ω"));
        slots.set(1, text(rt, "語"));
        slots.set(
            4,
            string::concat(rt, original, string(slots[0])).expect("first branch"),
        );
        slots.set(
            5,
            string::concat(rt, original, string(slots[1])).expect("second branch"),
        );
        slots.set(0, text(rt, "😀"));
        slots.set(
            4,
            string::concat(rt, string(slots[4]), string(slots[0])).expect("widen"),
        );
        support::collect(rt);
        assert_eq!(support::text(slots[2]), "abc\0XYZ".repeat(320));
        assert_eq!(support::text(slots[3]), snapshot);
        assert_eq!(string::cached_hash(string(slots[3])), Some(hash));
        assert_eq!(support::text(slots[4]), format!("{snapshot}Ω😀"));
        assert_eq!(support::text(slots[5]), format!("{snapshot}語"));
        assert_eq!(support::text(slots[6]), format!("{snapshot}abc"));
        assert_eq!(support::text(slots[7]), format!("{snapshot}\0XYZ"));
    });
    runtime.verify_heap();
}

#[test]
fn keyed_source_hash_matches_cpython() {
    // CPython 3.14.6 MAGIC_NUMBER 2b0e0d0a, interpreted little-endian.
    let key = 0x0A0D0E2B;
    for (source, expected) in [
        (&b"abc"[..], 0x4A7BE9A5F61B466E_u64),
        (&b""[..], 0xA46A3A65CBB7F561),
        (&b"abcdefgh"[..], 0xDAED25CC2B3FF877),
        (&b"abcdefghi"[..], 0x2F8379A43F41635C),
    ] {
        assert_eq!(objects::hashing::keyed_hash(source, key), expected);
    }
}

#[test]
fn repeat_preserves_capi_width_and_decodes_pairs_only_for_utf16() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    // A C extension can request four-byte storage for text containing only BMP units.
    let points = [0xDC00_u32, 0xD800, 0xDC00, 0xD800];
    let source = string::new_zeroed(rt, points.len(), 0x10_FFFF).expect("over-wide str");
    // SAFETY: the fresh four-byte payload holds exactly these four code points.
    unsafe {
        string::fresh_data_ptr(source)
            .cast::<u32>()
            .copy_from_nonoverlapping(points.as_ptr(), points.len());
    }

    let value = source.value(rt);
    let python = objects::number::sequence_repeat(rt, value, 3).expect("Python repeat");
    let python = Gc::<Str>::exact(python).expect("exact str");
    assert_eq!(string::unit_width(python), 4);
    assert_eq!(string::code_points(python).collect::<Vec<_>>(), points.repeat(3));

    // UTF-16 joins the pair within each copy as well as across both boundaries.
    let js = string::repeat_utf16(rt, source, 3).expect("JS repeat");
    let js = Gc::<Str>::exact(js).expect("exact str");
    assert_eq!(
        string::code_points(js).collect::<Vec<_>>(),
        [0xDC00, 0x1_0000, 0x1_0000, 0x1_0000, 0x1_0000, 0x1_0000, 0xD800]
    );
    runtime.verify_heap();
}

#[test]
fn substring_reuses_full_ranges_and_copies_once_with_canonical_width() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let source = string::from_code_points(rt, &[0x1F600, 65, 233, 937, 0xD800, 0x10_FFFF])
        .expect("mixed-width source");
    let owner = Gc::<Str>::downcast(source).expect("str");
    let before = rt.heap().stats().objects_allocated;
    assert_eq!(
        string::substring(rt, owner, 0, 6).expect("full range"),
        source
    );
    assert_eq!(
        string::substring(rt, owner, 6, 6).expect("empty range"),
        rt.shared().consts.empty_str
    );
    assert_eq!(rt.heap().stats().objects_allocated, before);

    for (start, end, expected, width) in [
        (1, 3, &[65, 233][..], 1),
        (3, 5, &[937, 0xD800][..], 2),
        (0, 1, &[0x1F600][..], 4),
    ] {
        let before = rt.heap().stats().objects_allocated;
        let value = string::substring(rt, owner, start, end).expect("proper range");
        assert_eq!(rt.heap().stats().objects_allocated, before + 1);
        let value = Gc::<Str>::downcast(value).expect("substring");
        assert_eq!(string::code_points(value).collect::<Vec<_>>(), expected);
        assert_eq!(value.size(), inline_size(expected.len(), width));
    }
    assert_eq!(
        string::substring(rt, owner, 1, 2).expect("cached character"),
        rt.shared().consts.latin1_chars[65]
    );
    runtime.verify_heap();
}

#[test]
fn utf16_append_matches_materialized_ranges_without_the_extra_object() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let exact = |v| Gc::<Str>::exact(v).expect("exact string");
    for points in [
        &[65, 0, 233, 66][..],
        &[0x100, 65, 0xd800, 0xdc00, 66],
        &[0x1f600, 65, 233, 0xd800, 0xdc00, 0x1f680],
    ] {
        let source = exact(string::from_code_points(rt, points).expect("source"));
        let size = string::utf16_len(source);
        for prefix in [&[][..], &[65], &[0xdc00, 0xd800], &[0xd800, 0xdc00, 0xd800]] {
            let left = exact(string::from_code_points(rt, prefix).expect("prefix"));
            for start in 0..=size {
                for end in start..=size {
                    let slice = exact(string::utf16_substring(rt, source, start, end).expect("slice"));
                    let expected = exact(string::concat_utf16(rt, left, slice).expect("concat"));
                    let before = rt.heap().stats().objects_allocated;
                    let got = exact(string::append_utf16_substring(rt, left, source, start as i64, end as i64)
                        .expect("append"));
                    assert!(rt.heap().stats().objects_allocated - before <= 1, "temporary slice allocated");
                    assert!(string::eq(got, expected), "prefix={prefix:x?} points={points:x?} range={start}..{end}");
                    assert_eq!(string::unit_width(got), string::unit_width(expected));
                    assert_eq!(string::is_ascii(got), string::is_ascii(expected));
                }
            }
        }
    }
    runtime.verify_heap();
}

#[test]
fn getnewargs_and_sizeof_cover_all_string_representations() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    // CPython 3.14.6 __getnewargs__ is (an exact copy of the payload,).
    // __sizeof__ intentionally reports X2's allocation, not CPython's different headers.
    for input in ["", "abc", "é", "Ω", "😀"] {
        let source = text(rt, input);
        let arguments = method(rt, source, "__getnewargs__", &[]).expect("new arguments");
        assert_eq!(container::len(rt, arguments).expect("tuple length"), 1);
        let argument =
            container::getitem(rt, arguments, Value::int(0).expect("small")).expect("argument");
        assert!(argument.is_str());
        assert_eq!(support::text(argument), input);
        let expected = typeops::allocation_size(rt, source);
        let size = method(rt, source, "__sizeof__", &[]).expect("size");
        assert_eq!(objects::int::to_i64(size), Some(expected as i64));
    }
    let source = string::from_code_points(rt, &[0xD800]).expect("surrogate");
    let arguments = method(rt, source, "__getnewargs__", &[]).expect("surrogate args");
    let argument =
        container::getitem(rt, arguments, Value::int(0).expect("small")).expect("argument");
    assert!(argument.is_str());
    assert_eq!(
        string::code_point_at(Gc::downcast(argument).expect("str"), 0),
        0xD800
    );
    let expected = typeops::allocation_size(rt, source);
    let size = method(rt, source, "__sizeof__", &[]).expect("surrogate size");
    assert_eq!(objects::int::to_i64(size), Some(expected as i64));
    runtime.verify_heap();
}

#[test]
fn unchanged_subclass_operations_match_cpython_result_types() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let name = text(rt, "UnchangedString");
    let str_type = rt.ty(BuiltinType::Str).value(rt);
    let bases = tuple::from_slice(rt, &[str_type]).expect("bases");
    let namespace = dict::new(rt).expect("namespace");
    let metaclass = rt.ty(BuiltinType::Type);
    let class = typeops::call_type(rt, metaclass, &[name, bases, namespace], Value::NONE)
        .expect("str subclass");
    let class = Gc::<Type>::downcast(class).expect("class");
    let zero = [Value::int(0).expect("small")];
    let absent = text(rt, "not-present");
    let replacement = text(rt, "x");
    let needle = text(rt, "a");
    let replace_miss = [absent, replacement];
    let replace_zero = [needle, replacement, zero[0]];
    let empty_spec = [text(rt, "")];
    let mapping = [dict::new(rt).expect("empty mapping")];

    // CPython 3.14.6 returns exact str for these unchanged operations,
    // independently of whether the subclass payload is ASCII, wide, or empty.
    for input in ["abc", "éΩ😀", ""] {
        let source = text(rt, input);
        let instance = typeops::call_type(rt, class, &[source], Value::NONE).expect("instance");
        let full = string::substring(
            rt,
            Gc::downcast(instance).expect("str"),
            0,
            input.chars().count(),
        )
        .expect("full substring");
        assert!(full.is_str());
        assert_ne!(full, instance);
        assert_eq!(support::text(full), input);
        for (name, args) in [
            ("strip", &[][..]),
            ("lstrip", &[][..]),
            ("rstrip", &[][..]),
            ("ljust", &zero[..]),
            ("rjust", &zero[..]),
            ("center", &zero[..]),
            ("zfill", &zero[..]),
            ("replace", &replace_miss[..]),
            ("replace", &replace_zero[..]),
            ("expandtabs", &[][..]),
            ("__format__", &empty_spec[..]),
        ] {
            let result = method(rt, instance, name, args).expect("unchanged method");
            assert!(result.is_str(), "{name}");
            assert_eq!(support::text(result), input, "{name}");
        }

        // The no-op nonempty format cases deliberately differ: CPython
        // preserves a nonempty subclass, but normalizes an empty result.
        for spec in ["s", "0", ".10s"] {
            let spec = text(rt, spec);
            let result = method(rt, instance, "__format__", &[spec]).expect("no-op format spec");
            if input.is_empty() {
                assert!(result.is_str());
            } else {
                assert_eq!(result, instance);
            }
            assert_eq!(support::text(result), input);
        }
        for (name, args) in [("format", &[][..]), ("format_map", &mapping[..])] {
            let result = method(rt, instance, name, args).expect("literal format");
            if input.is_empty() {
                assert!(result.is_str());
            } else {
                assert_eq!(result, instance);
            }
            assert_eq!(support::text(result), input);
        }
    }
    runtime.verify_heap();
}

#[test]
fn ascii_writer_fills_once_validates_and_preserves_singletons() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let calls = core::cell::Cell::new(0);
    let before = rt.heap().stats().objects_allocated;
    let value = string::from_ascii_fn(rt, 16, |units| {
        calls.set(calls.get() + 1);
        assert!(units.iter().all(|&unit| unit == 0));
        units.copy_from_slice(b"0123456789abcdef");
    })
    .expect("filled ASCII");
    assert_eq!(calls.get(), 1);
    assert_eq!(rt.heap().stats().objects_allocated, before + 1);
    let owner = Gc::<Str>::downcast(value).expect("str");
    assert_eq!(support::text(value), "0123456789abcdef");
    assert!(string::is_ascii(owner));
    assert!(!string::is_interned(owner));
    assert_eq!(string::cached_hash(owner), None);
    assert_eq!(owner.size(), size_of::<Str>() + 17);

    let empty = string::from_ascii_fn(rt, 0, |units| {
        calls.set(calls.get() + 1);
        assert!(units.is_empty());
    })
    .expect("empty ASCII");
    assert_eq!(empty, rt.shared().consts.empty_str);
    let single = string::from_ascii_fn(rt, 1, |units| {
        assert_eq!(units, &[0]);
        units[0] = b'A';
    })
    .expect("single ASCII");
    assert_eq!(single, rt.shared().consts.latin1_chars[65]);
    assert_eq!(calls.get(), 2);

    for length in [1, 17] {
        let invalid = string::from_ascii_fn(rt, length, |units| {
            units.fill(b'a');
            units[length - 1] = 0x80;
        });
        assert!(invalid.is_err());
        assert_eq!(
            support::describe_pending(rt),
            "SystemError: from_ascii_fn() fill produced non-ASCII bytes"
        );
        assert!(rt.catch(objects::Exc::SystemError));
    }
    let impossible = string::from_ascii_fn(rt, usize::MAX, |_| {
        panic!("an impossible allocation must not call fill");
    });
    assert!(impossible.is_err());
    assert!(rt.catch(objects::Exc::MemoryError));
    runtime.verify_heap();
}

#[test]
fn canonical_storage_surrogates_and_oracle_hashes() {
    let mut runtime = support::Runtime::new();
    runtime.shared_mut().hash_key = [0, 0];
    let rt = &mut *runtime;
    // CPython 3.14.6 with PYTHONHASHSEED=0, whose SipHash-1-3 key is all zero.
    for (points, expected_hash, width) in [
        (&[][..], 0, 1),
        (&[97, 98, 99][..], -4_594_863_902_769_663_758, 1),
        (&[0xE9][..], 6_047_309_291_227_476_195, 1),
        (&[0x3A9][..], -4_435_444_875_665_441_047, 2),
        (&[0x1F600][..], -3_536_540_696_076_613_844, 4),
        (&[0xD800][..], 5_926_611_903_945_376_553, 2),
        (&[97, 0xDCFF][..], -3_792_299_916_258_280_469, 2),
    ] {
        let value = string::from_code_points(rt, points).expect("code points");
        let owner = Gc::<Str>::downcast(value).expect("str");
        assert_eq!(string::len(owner), points.len());
        assert_eq!(owner.size(), inline_size(points.len(), width));
        assert_eq!(string::code_points(owner).collect::<Vec<_>>(), points);
        assert_eq!(string::hash(rt, owner), expected_hash);
        assert_eq!(string::cached_hash(owner), Some(expected_hash));
    }
    let invalid = string::from_code_points(rt, &[0x11_0000]);
    assert!(invalid.is_err());
    assert!(rt.catch(objects::Exc::ValueError));
    runtime.verify_heap();
}

#[test]
fn repr_quote_choice_nonprintables_and_ascii() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for (points, expected, ascii) in [
        (&[39][..], "\"'\"", "\"'\""),
        (&[39, 34][..], "'\\'\"'", "'\\'\"'"),
        (
            &[0, 9, 10, 13, 92, 127][..],
            "'\\x00\\t\\n\\r\\\\\\x7f'",
            "'\\x00\\t\\n\\r\\\\\\x7f'",
        ),
        (
            &[0xE9, 0x3A9, 0x1F600][..],
            "'éΩ😀'",
            "'\\xe9\\u03a9\\U0001f600'",
        ),
        (
            &[0xD800, 0x2028, 0x2029, 0x10_FFFF][..],
            "'\\ud800\\u2028\\u2029\\U0010ffff'",
            "'\\ud800\\u2028\\u2029\\U0010ffff'",
        ),
    ] {
        let value = string::from_code_points(rt, points).expect("code points");
        assert_eq!(
            support::text(repr::repr(rt, value).expect("repr")),
            expected
        );
        assert_eq!(support::text(repr::ascii(rt, value).expect("ascii")), ascii);
    }
}

#[test]
fn weak_interning_hashes_and_canonical_sequence_results() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let a = text(rt, "not automatically interned Ω😀");
    let b = text(rt, "not automatically interned Ω😀");
    let a = intern::intern(rt, Gc::downcast(a).expect("str")).expect("intern");
    let b = intern::intern(rt, Gc::downcast(b).expect("str")).expect("intern");
    assert_eq!(a, b);
    let count = string::interned_count(rt);
    assert_ne!(count, 0);
    let duplicate = intern::intern(rt, Gc::downcast(a).expect("str")).expect("duplicate intern");
    assert_eq!(duplicate, a);
    assert_eq!(string::interned_count(rt), count);
    assert!(string::cached_hash(Gc::downcast(a).expect("str")).is_some());
    rt.collect();
    let c = text(rt, "not automatically interned Ω😀");
    assert_eq!(
        intern::intern(rt, Gc::downcast(c).expect("str")).expect("intern"),
        a
    );
    let item = container::getitem(rt, a, Value::int(-1).expect("small int")).expect("index");
    assert_eq!(support::text(item), "😀");
    let iterator = container::iter(rt, item).expect("iterator");
    assert_eq!(
        support::text(container::next(rt, iterator).expect("next").expect("item")),
        "😀"
    );
    assert_eq!(container::next(rt, iterator).expect("exhaustion"), None);
    let source = text(rt, "😀aΩb");
    let class = rt.ty(BuiltinType::Slice);
    let part = typeops::call_type(
        rt,
        class,
        &[Value::NONE, Value::NONE, Value::int(-1).expect("small int")],
        Value::NONE,
    )
    .expect("slice");
    assert!(Gc::<slice::Slice>::downcast(part).is_some());
    assert_eq!(
        support::text(container::getitem(rt, source, part).expect("slice result")),
        "bΩa😀"
    );
    let narrow = typeops::call_type(
        rt,
        class,
        &[Value::int(1).expect("small"), Value::int(2).expect("small")],
        Value::NONE,
    )
    .expect("slice");
    let narrow = container::getitem(rt, source, narrow).expect("narrow slice");
    assert_eq!(narrow, rt.shared().consts.latin1_chars[97]);
    runtime.verify_heap();
}

#[test]
fn str_subclasses_keep_storage_but_methods_return_exact_strings() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let name = text(rt, "S");
    let base = rt.ty(BuiltinType::Str).value(rt);
    let bases = tuple::from_slice(rt, &[base]).expect("bases");
    let namespace = dict::new(rt).expect("namespace");
    let metaclass = rt.ty(BuiltinType::Type);
    let class = typeops::call_type(rt, metaclass, &[name, bases, namespace], Value::NONE)
        .expect("subclass");
    let class = Gc::<Type>::downcast(class).expect("type");
    let source = text(rt, "é😀");
    let instance = typeops::call_type(rt, class, &[source], Value::NONE).expect("str subclass");
    assert!(!instance.is_str());
    assert!(Gc::<Str>::downcast(instance).is_some());
    for name in ["__str__", "lower", "upper", "strip"] {
        let value = method(rt, instance, name, &[]).expect("method");
        assert!(value.is_str());
    }
    let empty = text(rt, "");
    let result = method(rt, instance, "__add__", &[empty]).expect("concat");
    assert!(result.is_str());
    assert_eq!(support::text(result), "é😀");
    let missing = text(rt, "missing");
    let partition = method(rt, instance, "partition", &[missing]).expect("partition miss");
    assert_eq!(
        container::getitem(rt, partition, Value::int(0).expect("small")).expect("first"),
        instance
    );
    let partition = method(rt, source, "partition", &[instance]).expect("subclass separator");
    assert_eq!(
        container::getitem(rt, partition, Value::int(1).expect("small")).expect("separator"),
        instance
    );
    let custom = descr::new_native_function(rt, &CUSTOM_STR, instance).expect("native __str__");
    let name = text(rt, "__str__");
    typeops::type_setattr(rt, class, name, Some(custom)).expect("override __str__");
    let builtin = rt.ty(BuiltinType::Str);
    let custom_result =
        typeops::call_type(rt, builtin, &[instance], Value::NONE).expect("custom str result");
    assert_eq!(custom_result, instance);
    let replacement = text(rt, "replacement");
    let custom =
        descr::new_native_function(rt, &CUSTOM_STR, replacement).expect("replacement __str__");
    typeops::type_setattr(rt, class, name, Some(custom)).expect("replace __str__");
    let arguments = method(rt, instance, "__getnewargs__", &[]).expect("subclass new arguments");
    let argument =
        container::getitem(rt, arguments, Value::int(0).expect("small")).expect("argument");
    assert!(argument.is_str());
    assert_eq!(support::text(argument), "é😀");
    let expected = typeops::allocation_size(rt, instance);
    let size = method(rt, instance, "__sizeof__", &[]).expect("subclass size");
    assert_eq!(objects::int::to_i64(size), Some(expected as i64));
    let before = rt.heap().stats().objects_allocated;
    let full = string::substring(rt, Gc::downcast(instance).expect("str"), 0, 2)
        .expect("subclass full range");
    assert_eq!(rt.heap().stats().objects_allocated, before + 1);
    assert!(full.is_str());
    assert_ne!(full, instance);
    assert_eq!(support::text(full), "é😀");
    runtime.verify_heap();
}
