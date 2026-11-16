//! CPython struct-sequence construction, tuple behavior and named-field regressions.
mod support;

use abi::Value;
use objects::attribute;
use objects::call;
use objects::compare;
use objects::container;
use objects::dict::{self, Dict};
use objects::hashing;
use objects::list::{self, List};
use objects::repr;
use objects::slice;
use objects::slots::{self, Change};
use objects::string;
use objects::structseq::{self, StructSeqField, StructSeqSpec};
use objects::tuple::{self, Tuple};
use objects::typeops;
use objects::{BuiltinType, Exc, Gc, PyResult, Rt, Type};

static TIME_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("tm_year", Some("year, for example, 1993")),
    StructSeqField::named("tm_mon", None),
    StructSeqField::named("tm_mday", None),
    StructSeqField::named("tm_hour", None),
    StructSeqField::named("tm_min", None),
    StructSeqField::named("tm_sec", None),
    StructSeqField::named("tm_wday", None),
    StructSeqField::named("tm_yday", None),
    StructSeqField::named("tm_isdst", None),
    StructSeqField::named("tm_zone", Some("abbreviation of timezone name")),
    StructSeqField::named("tm_gmtoff", None),
];
static TIME: StructSeqSpec = StructSeqSpec {
    name: "struct_time",
    module: "time",
    doc: Some("The time value as returned by gmtime()."),
    fields: TIME_FIELDS,
    n_in_sequence: 9,
    constructible: true,
};
static STAT_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("st_mode", None),
    StructSeqField::named("st_ino", None),
    StructSeqField::named("st_dev", None),
    StructSeqField::named("st_nlink", None),
    StructSeqField::named("st_uid", None),
    StructSeqField::named("st_gid", None),
    StructSeqField::named("st_size", None),
    StructSeqField::unnamed(),
    StructSeqField::unnamed(),
    StructSeqField::unnamed(),
    StructSeqField::named("st_atime", None).with_default_from(7),
    StructSeqField::named("st_mtime", None).with_default_from(8),
    StructSeqField::named("st_ctime", None).with_default_from(9),
    StructSeqField::named("st_atime_ns", None),
    StructSeqField::named("st_mtime_ns", None),
    StructSeqField::named("st_ctime_ns", None),
    StructSeqField::named("st_blksize", None),
    StructSeqField::named("st_blocks", None),
    StructSeqField::named("st_rdev", None),
    StructSeqField::named("st_flags", None),
    StructSeqField::named("st_gen", None),
    StructSeqField::named("st_birthtime", None),
];
static STAT: StructSeqSpec = StructSeqSpec {
    name: "stat_result",
    module: "os",
    doc: None,
    fields: STAT_FIELDS,
    n_in_sequence: 10,
    constructible: true,
};
static TERMINAL_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("columns", None),
    StructSeqField::named("lines", None),
];
static TERMINAL: StructSeqSpec = StructSeqSpec {
    name: "terminal_size",
    module: "os",
    doc: None,
    fields: TERMINAL_FIELDS,
    n_in_sequence: 2,
    constructible: true,
};
static VERSION_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("major", None),
    StructSeqField::named("minor", None),
    StructSeqField::named("micro", None),
    StructSeqField::named("releaselevel", None),
    StructSeqField::named("serial", None),
];
static VERSION: StructSeqSpec = StructSeqSpec {
    name: "version_info",
    module: "sys",
    doc: None,
    fields: VERSION_FIELDS,
    n_in_sequence: 5,
    constructible: false,
};

const fn integer(value: i64) -> Value {
    Value::int(value).expect("small integer")
}
fn attr(rt: &mut Rt, value: Value, name: &str) -> PyResult<Value> {
    let name = string::from_str(rt, name)?;
    attribute::getattr(rt, value, name)
}
fn text_repr(rt: &mut Rt, value: Value) -> String {
    support::text(repr::repr(rt, value).expect("repr"))
}
fn sequence(rt: &mut Rt, length: usize) -> Value {
    let values = list::from_slice(rt, &[]).expect("list");
    let list = Gc::<List>::downcast(values).expect("list");
    for index in 0..length {
        list::append(rt, list, integer(index as i64)).expect("append");
    }
    values
}
fn invoke(rt: &mut Rt, ty: Gc<Type>, args: &[Value]) -> PyResult<Value> {
    let callable = ty.value(rt);
    call::call(rt, callable, args, Value::NONE)
}
fn call_kw(
    rt: &mut Rt,
    callable: Value,
    args: &[Value],
    keywords: &[(&str, Value)],
) -> PyResult<Value> {
    let total = args.len() + keywords.len();
    support::with_roots(rt, total + keywords.len(), |rt, slots| {
        slots[..args.len()].copy_from_slice(args);
        for (index, &(name, value)) in keywords.iter().enumerate() {
            slots[args.len() + index] = value;
            slots[total + index] = string::from_str(rt, name)?;
        }
        let names = tuple::from_slice(rt, &slots[total..])?;
        call::call(rt, callable, &slots[..total], names)
    })
}
fn replace(rt: &mut Rt, value: Value, keywords: &[(&str, Value)]) -> PyResult<Value> {
    let callable = attr(rt, value, "__replace__")?;
    call_kw(rt, callable, &[], keywords)
}
fn mapping(rt: &mut Rt, name: &str, value: Value) -> Value {
    let mapping = dict::new(rt).expect("dict");
    let key = string::from_str(rt, name).expect("key");
    dict::setitem(rt, Gc::<Dict>::downcast(mapping).expect("dict"), key, value).expect("set dict");
    mapping
}

#[test]
fn visible_tuple_semantics_ignore_hidden_named_fields() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let ty = structseq::new_type(rt, &TIME).expect("structseq type");
    let values = sequence(rt, 9);
    let value = invoke(rt, ty, &[values]).expect("constructor");
    assert_eq!(container::len(rt, value).expect("length"), 9);
    assert_eq!(
        container::getitem(rt, value, integer(-1)).expect("item"),
        integer(8)
    );
    assert_eq!(attr(rt, value, "tm_zone").expect("zone"), Value::NONE);
    assert_eq!(attr(rt, value, "tm_gmtoff").expect("offset"), Value::NONE);
    let expected = tuple::from_slice(
        rt,
        &[
            integer(0),
            integer(1),
            integer(2),
            integer(3),
            integer(4),
            integer(5),
            integer(6),
            integer(7),
            integer(8),
        ],
    )
    .expect("tuple");
    assert!(compare::eq(rt, value, expected).expect("tuple equality"));
    assert_eq!(
        hashing::hash(rt, value).expect("hash"),
        hashing::hash(rt, expected).expect("hash")
    );
    let key = slice::new(rt, integer(1), integer(4), Value::NONE).expect("slice");
    let selected = container::getitem(rt, value, key).expect("slice");
    assert!(selected.is_tuple());
    assert_eq!(text_repr(rt, selected), "(1, 2, 3)");
    let iterator = container::iter(rt, value).expect("iterator");
    for index in 0..9 {
        assert_eq!(
            container::next(rt, iterator).expect("next"),
            Some(integer(index))
        );
    }
    assert_eq!(container::next(rt, iterator).expect("exhaustion"), None);
    assert_eq!(
        text_repr(rt, value),
        "time.struct_time(tm_year=0, tm_mon=1, tm_mday=2, tm_hour=3, tm_min=4, tm_sec=5, tm_wday=6, tm_yday=7, tm_isdst=8)"
    );
}

#[test]
fn hidden_fields_survive_collection_and_reduce_separately() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let ty = structseq::new_type(rt, &TIME).expect("type");
    let source = sequence(rt, 9);
    let zone = string::from_str(rt, "UTC").expect("zone");
    let extras = mapping(rt, "tm_zone", zone);
    let value = invoke(rt, ty, &[source, extras]).expect("constructor");
    rt.collect();
    assert_eq!(
        support::text(attr(rt, value, "tm_zone").expect("zone")),
        "UTC"
    );
    let method = attr(rt, value, "__reduce__").expect("reduce");
    let reduced = call::call(rt, method, &[], Value::NONE).expect("reduce call");
    let reduced = Gc::<Tuple>::downcast(reduced).expect("reduce pair");
    assert_eq!(tuple::item(reduced, 0), ty.value(rt));
    let args = Gc::<Tuple>::downcast(tuple::item(reduced, 1)).expect("constructor args");
    assert_eq!(
        tuple::len(Gc::<Tuple>::downcast(tuple::item(args, 0)).expect("visible tuple")),
        9
    );
    let reconstructed = invoke(rt, ty, tuple::as_slice(&args)).expect("reconstruct");
    assert!(compare::eq(rt, value, reconstructed).expect("equal"));
    assert_eq!(
        support::text(attr(rt, reconstructed, "tm_zone").expect("zone")),
        "UTC"
    );
    runtime.verify_heap();
}

#[test]
fn metadata_members_are_documented_read_only_and_types_are_not_subclassable() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let ty = structseq::new_type(rt, &TIME).expect("type");
    let class = ty.value(rt);
    assert_eq!(attr(rt, class, "n_fields").expect("count"), integer(11));
    assert_eq!(
        attr(rt, class, "n_sequence_fields").expect("count"),
        integer(9)
    );
    assert_eq!(
        attr(rt, class, "n_unnamed_fields").expect("count"),
        integer(0)
    );
    let matches = attr(rt, class, "__match_args__").expect("match args");
    assert_eq!(container::len(rt, matches).expect("length"), 9);
    let member = attr(rt, class, "tm_year").expect("member");
    assert_eq!(rt.type_of(member), rt.ty(BuiltinType::MemberDescriptor));
    assert_eq!(
        support::text(attr(rt, member, "__doc__").expect("doc")),
        "year, for example, 1993"
    );
    assert_eq!(attr(rt, member, "__objclass__").expect("owner"), class);
    let source = sequence(rt, 9);
    let value = invoke(rt, ty, &[source]).expect("instance");
    let name = string::from_str(rt, "tm_year").expect("name");
    assert!(attribute::setattr(rt, value, name, integer(7)).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "AttributeError: readonly attribute"
    );
    rt.clear_exception();
    assert!(attribute::delattr(rt, value, name).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "AttributeError: readonly attribute"
    );
    rt.clear_exception();
    let bases = tuple::from_slice(rt, &[class]).expect("bases");
    let name = string::from_str(rt, "Child").expect("name");
    let ns = dict::new(rt).expect("namespace");
    let metatype = rt.ty(BuiltinType::Type);
    assert!(typeops::call_type(rt, metatype, &[name, bases, ns], Value::NONE).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: type 'time.struct_time' is not an acceptable base type"
    );
    rt.clear_exception();
    assert!(attribute::setattr(rt, class, name, integer(1)).is_err());
    assert!(rt.pending_matches(Exc::TypeError));
    rt.clear_exception();
}

#[test]
fn constructor_accepts_sequence_and_dict_keywords_and_reports_exact_errors() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let ty = structseq::new_type(rt, &TIME).expect("type");
    let class = ty.value(rt);
    let source = sequence(rt, 9);
    let extras = mapping(rt, "tm_gmtoff", integer(3600));
    let value = call_kw(rt, class, &[], &[("sequence", source), ("dict", extras)])
        .expect("keyword constructor");
    assert_eq!(attr(rt, value, "tm_gmtoff").expect("offset"), integer(3600));
    assert!(invoke(rt, ty, &[]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: structseq() missing required argument 'sequence' (pos 1)"
    );
    rt.clear_exception();
    let short = sequence(rt, 3);
    assert!(invoke(rt, ty, &[short]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: time.struct_time() takes an at least 9-sequence (3-sequence given)"
    );
    rt.clear_exception();
    let long = sequence(rt, 12);
    assert!(invoke(rt, ty, &[long]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: time.struct_time() takes an at most 11-sequence (12-sequence given)"
    );
    rt.clear_exception();
    assert!(invoke(rt, ty, &[source, integer(3)]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: time.struct_time() takes a dict as second arg, if any"
    );
    rt.clear_exception();
    assert!(invoke(rt, ty, &[integer(3)]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: constructor requires a sequence"
    );
    rt.clear_exception();
    let duplicate = mapping(rt, "tm_year", integer(2026));
    assert!(invoke(rt, ty, &[source, duplicate]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: time.struct_time() got duplicate or unexpected field name(s)"
    );
    rt.clear_exception();
}

#[test]
fn replace_preserves_hidden_fields_and_rejects_unknown_keywords() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let ty = structseq::new_type(rt, &TIME).expect("type");
    let source = sequence(rt, 11);
    let value = invoke(rt, ty, &[source]).expect("instance");
    let zone = string::from_str(rt, "UTC").expect("zone");
    let replaced =
        replace(rt, value, &[("tm_year", integer(2026)), ("tm_zone", zone)]).expect("replace");
    assert_ne!(value, replaced);
    assert_eq!(attr(rt, replaced, "tm_year").expect("year"), integer(2026));
    assert_eq!(
        support::text(attr(rt, replaced, "tm_zone").expect("zone")),
        "UTC"
    );
    assert_eq!(
        attr(rt, replaced, "tm_gmtoff").expect("offset"),
        integer(10)
    );
    assert_eq!(attr(rt, value, "tm_year").expect("original"), integer(0));
    assert!(replace(rt, value, &[("bad", integer(1)), ("zzz", integer(2))]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: Got unexpected field name(s): ['bad', 'zzz']"
    );
    rt.clear_exception();
}

#[test]
fn unnamed_visible_fields_have_stat_result_repr_aliases_and_replace_restriction() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let ty = structseq::new_type(rt, &STAT).expect("type");
    let source = sequence(rt, 10);
    let extras = mapping(rt, "st_atime", integer(42));
    let value = invoke(rt, ty, &[source, extras]).expect("stat result");
    assert_eq!(attr(rt, value, "st_atime").expect("atime"), integer(42));
    assert_eq!(
        attr(rt, value, "st_mtime").expect("mtime default"),
        integer(8)
    );
    assert_eq!(
        container::getitem(rt, value, integer(7)).expect("raw time"),
        integer(7)
    );
    assert_eq!(
        attr(rt, value, "st_atime_ns").expect("ns default"),
        Value::NONE
    );
    assert_eq!(
        text_repr(rt, value),
        "os.stat_result(st_mode=0, st_ino=1, st_dev=2, st_nlink=3, st_uid=4, st_gid=5, st_size=6, st_atime=7, st_mtime=8, st_ctime=9)"
    );
    let class = ty.value(rt);
    assert_eq!(
        attr(rt, class, "n_unnamed_fields").expect("count"),
        integer(3)
    );
    let matches = attr(rt, class, "__match_args__").expect("matches");
    assert_eq!(container::len(rt, matches).expect("length"), 7);
    assert!(replace(rt, value, &[]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: __replace__() is not supported for os.stat_result because it has unnamed field(s)"
    );
    rt.clear_exception();
}

#[test]
fn fixed_length_and_native_default_aliases_follow_the_same_field_model() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let terminal = structseq::new_type(rt, &TERMINAL).expect("terminal type");
    let value = structseq::new(rt, terminal, &[integer(80), integer(24)]).expect("native terminal");
    assert_eq!(
        text_repr(rt, value),
        "os.terminal_size(columns=80, lines=24)"
    );
    let short = sequence(rt, 1);
    assert!(invoke(rt, terminal, &[short]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: os.terminal_size() takes a 2-sequence (1-sequence given)"
    );
    rt.clear_exception();
    let stat = structseq::new_type(rt, &STAT).expect("stat type");
    let value = structseq::new(
        rt,
        stat,
        &[
            integer(0),
            integer(1),
            integer(2),
            integer(3),
            integer(4),
            integer(5),
            integer(6),
            integer(7),
            integer(8),
            integer(9),
        ],
    )
    .expect("native stat");
    assert_eq!(attr(rt, value, "st_atime").expect("default"), integer(7));
    assert_eq!(attr(rt, value, "st_mtime").expect("default"), integer(8));
    assert_eq!(attr(rt, value, "st_ctime").expect("default"), integer(9));
    runtime.verify_heap();
}

#[test]
fn disabled_structseq_construction_survives_base_namespace_mutation_and_slot_refresh() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let disabled = structseq::new_type(rt, &VERSION).expect("disabled type");
    let enabled = structseq::new_type(rt, &TIME).expect("public type");
    let base = rt.ty(BuiltinType::Tuple);
    let namespace = Gc::<Dict>::downcast(base.dict.get()).expect("tuple namespace");
    let marker = string::from_str(rt, "structseq_refresh_marker").expect("attribute name");
    dict::setitem(rt, namespace, marker, integer(1)).expect("native namespace update");
    slots::type_modified(rt, base, Change::Hierarchy).expect("refresh tuple and its subclasses");

    let source = sequence(rt, 5);
    assert!(invoke(rt, disabled, &[source]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: cannot create 'sys.version_info' instances"
    );
    rt.clear_exception();

    let base_value = base.value(rt);
    let tuple_new = attr(rt, base_value, "__new__").expect("tuple constructor");
    let class = disabled.value(rt);
    assert!(call::call(rt, tuple_new, &[class, source], Value::NONE).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: cannot create 'sys.version_info' instances"
    );
    rt.clear_exception();

    let public_source = sequence(rt, 9);
    let public = invoke(rt, enabled, &[public_source]).expect("public constructor still works");
    assert_eq!(attr(rt, public, "tm_year").expect("year"), integer(0));
    let level = string::from_str(rt, "final").expect("release level");
    let native = structseq::new(
        rt,
        disabled,
        &[integer(3), integer(14), integer(6), level, integer(0)],
    )
    .expect("native factory remains available");
    let copy = replace(rt, native, &[("micro", integer(7))]).expect("native replacement");
    assert_eq!(attr(rt, copy, "micro").expect("micro"), integer(7));
    runtime.verify_heap();
}

#[test]
fn disabled_constructor_still_allows_native_factory_and_replace() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let ty = structseq::new_type(rt, &VERSION).expect("type");
    let level = string::from_str(rt, "final").expect("release level");
    let value = structseq::new(
        rt,
        ty,
        &[integer(3), integer(14), integer(6), level, integer(0)],
    )
    .expect("native factory");
    assert_eq!(
        text_repr(rt, value),
        "sys.version_info(major=3, minor=14, micro=6, releaselevel='final', serial=0)"
    );
    let source = sequence(rt, 5);
    assert!(invoke(rt, ty, &[source]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: cannot create 'sys.version_info' instances"
    );
    rt.clear_exception();
    let copy = replace(rt, value, &[("micro", integer(7))]).expect("replace bypasses constructor");
    assert_eq!(attr(rt, copy, "micro").expect("micro"), integer(7));
    runtime.verify_heap();
}
