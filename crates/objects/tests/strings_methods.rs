//! Tests string methods.

mod support;

use abi::Value;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, attribute, call, container,
    descr, dict, int, list, repr, string, tuple, typeops,
};

fn text(rt: &mut Rt, value: &str) -> Value {
    string::from_str(rt, value).expect("string allocation")
}
fn method(rt: &mut Rt, this: Value, name: &str, args: &[Value]) -> PyResult<Value> {
    let name = text(rt, name);
    let method = attribute::getattr(rt, this, name)?;
    call::call(rt, method, args, Value::NONE)
}
const fn small(value: i64) -> Value {
    Value::int(value).expect("small integer")
}
fn shown(rt: &mut Rt, value: Value) -> String {
    support::text(repr::repr(rt, value).expect("repr"))
}

fn hash_once(rt: &mut Rt, counter: Value) -> PyResult<Value> {
    let counter = Gc::<list::List>::downcast(counter).expect("bound counter list");
    let previous = list::getitem(rt, counter, small(0))?;
    if previous != small(0) {
        return Err(rt.raise(Exc::ValueError, "hashed more than once"));
    }
    list::setitem(rt, counter, small(0), small(1))?;
    Ok(small(1))
}
static HASH_ONCE: MethodDef = MethodDef::method("__hash__", NativeFn::NoArgs(hash_once));

#[test]
fn full_mapping_and_final_sigma_state_machines() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for (input, name, expected) in [
        ("AΣ", "lower", "aς"),
        ("AΣ\u{301}", "lower", "aς\u{301}"),
        ("AΣ\u{301}A", "lower", "aσ\u{301}a"),
        ("Σ", "lower", "σ"),
        ("\u{345}Σ", "lower", "\u{345}σ"),
        ("AΣ\u{345}A", "lower", "aσ\u{345}a"),
        ("AΣ\u{345}A", "title", "Aσ\u{345}a"),
        ("aΣ aΣ", "capitalize", "Aς aς"),
        ("ǅA", "swapcase", "ǅa"),
        ("İß", "lower", "i\u{307}ß"),
        ("İß", "upper", "İSS"),
        ("ß", "capitalize", "Ss"),
        ("Straße Σς", "casefold", "strasse σσ"),
    ] {
        let input = text(rt, input);
        assert_eq!(
            support::text(method(rt, input, name, &[]).expect("case method")),
            expected
        );
    }
}

#[test]
fn classification_empty_cased_ignorable_and_xid_exceptions() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for (input, name, expected) in [
        ("", "isascii", true),
        ("", "isprintable", true),
        ("", "isalpha", false),
        ("", "islower", false),
        ("", "istitle", false),
        ("", "isidentifier", false),
        ("²", "isdigit", true),
        ("²", "isdecimal", false),
        ("⅓", "isnumeric", true),
        ("A\u{345}", "isupper", false),
        ("A\u{345}", "istitle", true),
        ("ǅa", "istitle", true),
        ("ǅA", "istitle", false),
        ("_", "isidentifier", true),
        ("a\u{200C}", "isidentifier", true),
        ("a\u{200D}", "isidentifier", true),
        ("a・", "isidentifier", true),
        ("ⸯ", "isidentifier", false),
        ("aⸯ", "isidentifier", false),
        ("\u{309B}", "isidentifier", false),
        ("℘x", "isidentifier", true),
        ("class", "isidentifier", true),
        ("a\u{378}", "isidentifier", false),
    ] {
        let input = text(rt, input);
        assert_eq!(
            method(rt, input, name, &[]).expect("predicate"),
            Value::from_bool(expected),
            "{name}"
        );
    }
}

#[test]
fn whitespace_directional_splitting_and_line_boundaries() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let source = text(rt, "  a  b  ");
    let result = method(rt, source, "split", &[Value::NONE, small(0)]).expect("split");
    assert_eq!(shown(rt, result), "['a  b  ']");
    let result = method(rt, source, "rsplit", &[Value::NONE, small(0)]).expect("rsplit");
    assert_eq!(shown(rt, result), "['  a  b']");
    let lines = text(rt, "A\r\nB\u{1C}C\u{2028}\u{2029}");
    let result = method(rt, lines, "splitlines", &[Value::FALSE]).expect("splitlines");
    assert_eq!(shown(rt, result), "['A', 'B', 'C', '']");
    let result =
        method(rt, lines, "splitlines", &[Value::from_f64(1.5)]).expect("truthful keepends");
    assert_eq!(
        shown(rt, result),
        "['A\\r\\n', 'B\\x1c', 'C\\u2028', '\\u2029']"
    );
    let source = text(rt, "😀--😀--");
    let sep = text(rt, "--");
    let result = method(rt, source, "rsplit", &[sep, small(1)]).expect("rsplit");
    assert_eq!(shown(rt, result), "['😀--😀', '']");
    let empty = text(rt, "");
    assert!(method(rt, source, "split", &[empty, small(0)]).is_err());
    assert_eq!(support::describe_pending(rt), "ValueError: empty separator");
    rt.clear_exception();
}

#[test]
fn empty_needles_outside_bounds_and_lazy_affix_tuple_validation() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let source = text(rt, "abc");
    let empty = text(rt, "");
    for (name, expected) in [("find", -1), ("rfind", -1), ("count", 0)] {
        let result = method(rt, source, name, &[empty, small(4), Value::NONE]).expect("search");
        assert_eq!(int::to_i64(result), Some(expected));
    }
    assert_eq!(
        method(rt, source, "find", &[empty, small(3)]).expect("boundary"),
        small(3)
    );
    let a = text(rt, "a");
    let affixes = tuple::from_slice(rt, &[a, small(1)]).expect("tuple");
    assert_eq!(
        method(rt, source, "startswith", &[affixes]).expect("short circuit"),
        Value::TRUE
    );
    let x = text(rt, "x");
    assert!(method(rt, x, "startswith", &[affixes]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: tuple for startswith must only contain str, not int"
    );
    rt.clear_exception();
    let huge = int::from_str_radix(rt, "1000000000000000000000000000000000000000000", 10)
        .expect("large integer");
    assert!(method(rt, source, "split", &[small(1), huge]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "OverflowError: Python int too large to convert to C ssize_t"
    );
    rt.clear_exception();
    assert!(method(rt, source, "find", &[a, Value::from_f64(1.0)]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: slice indices must be integers or have an __index__ method"
    );
    rt.clear_exception();
}

/// `"".join` of one-character strs (the one-pass join of characters) gives CPython's string:
/// its text, `isascii()`, equality and hash match a string built directly, and a later part
/// that is no Latin-1 character (a word, an astral character, an int) joins or raises as
/// CPython does.
#[test]
fn joins_of_characters_match_strings_built_directly() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let empty = text(rt, "");
    for (parts, joined, ascii) in [
        (&["a", "c", "g", "t", "a"][..], "acgta", true),
        (&["a", "é", "b"][..], "aéb", false),
        (&["\u{7f}", "\u{80}"][..], "\u{7f}\u{80}", false),
        (&["a", "b", "cd"][..], "abcd", true),
        (&["a", "😀"][..], "a😀", false),
        (&["é", "Ω"][..], "éΩ", false),
    ] {
        let items: Vec<Value> = parts.iter().map(|part| text(rt, part)).collect();
        let items = list::from_slice(rt, &items).expect("list");
        let value = method(rt, empty, "join", &[items]).expect("join");
        assert_eq!(support::text(value), joined);
        let expected = text(rt, joined);
        let is_ascii = method(rt, value, "isascii", &[]).expect("isascii");
        assert_eq!(is_ascii, Value::from_bool(ascii), "{joined:?}");
        let equal = method(rt, value, "__eq__", &[expected]).expect("eq");
        assert_eq!(equal, Value::TRUE, "{joined:?}");
        let hash = method(rt, value, "__hash__", &[]).expect("hash");
        let expected_hash = method(rt, expected, "__hash__", &[]).expect("hash");
        assert_eq!(int::to_i64(hash), int::to_i64(expected_hash), "{joined:?}");
    }
    let a = text(rt, "a");
    let b = text(rt, "b");
    let items = list::from_slice(rt, &[a, b, small(1)]).expect("list");
    assert!(method(rt, empty, "join", &[items]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: sequence item 2: expected str instance, int found"
    );
    rt.clear_exception();
}

#[test]
fn replacement_padding_tabs_and_join_preserve_code_points() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let source = text(rt, "😀a");
    let empty = text(rt, "");
    let fill = text(rt, "Ω");
    let value = method(rt, source, "replace", &[empty, fill, small(2)]).expect("replace");
    assert_eq!(support::text(value), "Ω😀Ωa");
    let source = text(rt, "ab");
    let value = method(rt, source, "center", &[small(5), fill]).expect("center");
    assert_eq!(support::text(value), "ΩΩabΩ");
    let source = text(rt, "-😀");
    assert_eq!(
        support::text(method(rt, source, "zfill", &[small(5)]).expect("zfill")),
        "-000😀"
    );
    let source = text(rt, "a\t😀\u{2028}\tZ\r\t");
    assert_eq!(
        support::text(method(rt, source, "expandtabs", &[small(4)]).expect("tabs")),
        "a   😀\u{2028}  Z\r    "
    );
    let a = text(rt, "a");
    let b = text(rt, "😀");
    let items = tuple::from_slice(rt, &[a, b]).expect("tuple");
    assert_eq!(
        support::text(method(rt, fill, "join", &[items]).expect("join")),
        "aΩ😀"
    );
    let items = tuple::from_slice(rt, &[a, small(1)]).expect("tuple");
    assert!(method(rt, fill, "join", &[items]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: sequence item 1: expected str instance, int found"
    );
    rt.clear_exception();
    assert!(method(rt, fill, "join", &[small(1)]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: can only join an iterable"
    );
    rt.clear_exception();
}

#[test]
fn translation_mapping_values_deletions_and_surrogates() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let mapping = dict::new(rt).expect("dict");
    let owner = Gc::<dict::Dict>::downcast(mapping).expect("dict");
    let expansion = text(rt, "Ω😀");
    dict::setitem(rt, owner, small(97), expansion).expect("mapping");
    dict::setitem(rt, owner, small(98), Value::NONE).expect("deletion");
    dict::setitem(rt, owner, small(99), small(0xD800)).expect("surrogate");
    let source = text(rt, "abcd");
    let result = method(rt, source, "translate", &[mapping]).expect("translate");
    assert_eq!(
        string::code_points(Gc::downcast(result).expect("str")).collect::<Vec<_>>(),
        [0x3A9, 0x1F600, 0xD800, 100]
    );
    dict::setitem(rt, owner, small(100), Value::from_f64(1.0)).expect("invalid mapping");
    assert!(method(rt, source, "translate", &[mapping]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: character mapping must return integer, None or str"
    );
    rt.clear_exception();
    let key = text(rt, "a");
    let value = text(rt, "z");
    let input = dict::new(rt).expect("dict");
    dict::setitem(rt, Gc::downcast(input).expect("dict"), key, value).expect("table");
    let class = rt.ty(BuiltinType::Str).value(rt);
    let table = method(rt, class, "maketrans", &[input]).expect("maketrans");
    assert_eq!(
        container::getitem(rt, table, small(97)).expect("normalized key"),
        value
    );
    assert!(method(rt, class, "maketrans", &[input, Value::NONE]).is_err());
    assert!(rt.catch(Exc::TypeError));
    runtime.verify_heap();
}

#[test]
fn maketrans_traverses_dict_entries_without_rehashing_keys() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let counter = list::from_slice(rt, &[small(0)]).expect("counter");
    let hash = descr::new_native_function(rt, &HASH_ONCE, counter).expect("native hash");
    let namespace = dict::new(rt).expect("namespace");
    let hash_name = text(rt, "__hash__");
    dict::setitem(rt, Gc::downcast(namespace).expect("dict"), hash_name, hash).expect("hash entry");
    let name = text(rt, "StringKey");
    let str_type = rt.ty(BuiltinType::Str).value(rt);
    let bases = tuple::from_slice(rt, &[str_type]).expect("bases");
    let metaclass = rt.ty(BuiltinType::Type);
    let class = typeops::call_type(rt, metaclass, &[name, bases, namespace], Value::NONE)
        .expect("key class");
    let class = Gc::<Type>::downcast(class).expect("class");
    let a = text(rt, "a");
    let key = typeops::call_type(rt, class, &[a], Value::NONE).expect("key");
    let source = dict::new(rt).expect("source");
    let expansion = text(rt, "Ω😀");
    dict::setitem(rt, Gc::downcast(source).expect("dict"), key, expansion).expect("initial hash");
    let table = method(rt, str_type, "maketrans", &[source]).expect("must not hash again");
    assert_eq!(
        container::getitem(rt, table, small(97)).expect("translated entry"),
        expansion
    );
    assert_eq!(
        container::getitem(rt, counter, small(0)).expect("counter"),
        small(1)
    );
    runtime.verify_heap();
}

#[test]
fn keyword_binding_positional_only_arguments_and_duplicate_messages() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let source = text(rt, "aaa");
    let old = text(rt, "a");
    let new = text(rt, "Ω");
    let name = text(rt, "replace");
    let replace = attribute::getattr(rt, source, name).expect("replace method");
    let count_name = text(rt, "count");
    let count_names = tuple::from_slice(rt, &[count_name]).expect("keyword names");
    let result =
        call::call(rt, replace, &[old, new, small(1)], count_names).expect("keyword count");
    assert_eq!(support::text(result), "Ωaa");
    let old_name = text(rt, "old");
    let new_name = text(rt, "new");
    let names = tuple::from_slice(rt, &[old_name, new_name]).expect("keyword names");
    assert!(call::call(rt, replace, &[old, new], names).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: replace() takes at least 2 positional arguments (0 given)"
    );
    rt.clear_exception();

    let name = text(rt, "split");
    let split = attribute::getattr(rt, source, name).expect("split");
    let sep = text(rt, "sep");
    let names = tuple::from_slice(rt, &[sep]).expect("keyword names");
    assert!(call::call(rt, split, &[old, new], names).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: argument for split() given by name ('sep') and position (1)"
    );
    rt.clear_exception();

    let name = text(rt, "expandtabs");
    let expandtabs = attribute::getattr(rt, source, name).expect("expandtabs");
    let tabsize = text(rt, "tabsize");
    let names = tuple::from_slice(rt, &[tabsize]).expect("keyword names");
    assert!(call::call(rt, expandtabs, &[small(2), small(4)], names).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: expandtabs() takes at most 1 argument (2 given)"
    );
    rt.clear_exception();
}
