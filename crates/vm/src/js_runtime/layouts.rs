//! The own keys of the builtin constructors and their prototypes, in Bun 1.4.4's order and
//! with its attributes (`Reflect.ownKeys` and `Object.getOwnPropertyDescriptor` there).
//!
//! A builtin whose instance methods live on its Python type gets a prototype view of the
//! type (`class_prototype`); one with a JS dict prototype keeps it, reordered, with its
//! entries non-enumerable ([`properties::hide_entries`]) and a `constructor`. Keys x2
//! does not implement are skipped, and every key the tables do not list stays where it is.

use abi::rooted;
use objects::dict::{self, Dict};
use objects::slots::{self, Change};
use objects::{Gc, PyResult, Rt, Type, instance};

use super::class_prototype::{self, Key, Member};
use super::properties::{self, ACCESSOR, CONFIGURABLE, ENUMERABLE, WRITABLE};
use super::{PROTO_FIELD, is_proto_dict, name, new_proto_dict_rt, new_str, type_namespace};

static OBJECT_STATICS: &[Member] = &[
    Member::with(Key::Name("getPrototypeOf"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setPrototypeOf"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getOwnPropertyDescriptor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getOwnPropertyDescriptors"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getOwnPropertyNames"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getOwnPropertySymbols"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("keys"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("defineProperty"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("defineProperties"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("create"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("seal"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("freeze"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("preventExtensions"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("isSealed"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("isFrozen"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("isExtensible"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("is"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("assign"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("values"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("entries"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("fromEntries"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("hasOwn"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("groupBy"), WRITABLE | CONFIGURABLE),
];
static OBJECT_PROTO: &[Member] = &[
    Member::with(Key::Name("toString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toLocaleString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("valueOf"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("hasOwnProperty"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("propertyIsEnumerable"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("isPrototypeOf"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("__defineGetter__"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("__defineSetter__"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("__lookupGetter__"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("__lookupSetter__"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("__proto__"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static FUNCTION_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
];
static FUNCTION_PROTO: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("toString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("apply"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("call"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("bind"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("arguments"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("caller"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("hasInstance"), 0),
];
static ARRAY_STATICS: &[Member] = &[
    Member::with(Key::Name("from"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("of"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("isArray"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("fromAsync"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("species"), ACCESSOR | CONFIGURABLE),
];
static ARRAY_PROTO: &[Member] = &[
    Member::with(Key::Name("length"), WRITABLE),
    Member::with(Key::Name("toString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("values"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toLocaleString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("concat"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("fill"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("join"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("pop"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("push"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("reverse"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("shift"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("slice"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("sort"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("splice"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("unshift"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("every"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("forEach"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("some"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("indexOf"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("lastIndexOf"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("filter"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("flat"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("flatMap"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("reduce"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("reduceRight"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("map"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("keys"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("entries"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("find"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("findLast"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("findIndex"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("findLastIndex"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("includes"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("copyWithin"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("at"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toReversed"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toSorted"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toSpliced"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("with"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("iterator"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("unscopables"), CONFIGURABLE),
];
static MAP_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("groupBy"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("species"), ACCESSOR | CONFIGURABLE),
];
static MAP_PROTO: &[Member] = &[
    Member::with(Key::Name("clear"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("delete"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("entries"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("forEach"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("get"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("has"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("keys"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("set"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getOrInsert"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getOrInsertComputed"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("size"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("values"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("iterator"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("toStringTag"), CONFIGURABLE),
];
static SET_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Symbol("species"), ACCESSOR | CONFIGURABLE),
];
static SET_PROTO: &[Member] = &[
    Member::with(Key::Name("add"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("clear"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("delete"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("entries"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("forEach"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("has"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("keys"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("size"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("values"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("union"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("intersection"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("difference"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("symmetricDifference"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("isSubsetOf"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("isSupersetOf"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("isDisjointFrom"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("iterator"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("toStringTag"), CONFIGURABLE),
];
static WEAKMAP_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
];
static WEAKMAP_PROTO: &[Member] = &[
    Member::with(Key::Name("delete"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("get"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("has"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("set"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getOrInsert"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getOrInsertComputed"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("toStringTag"), CONFIGURABLE),
];
static WEAKSET_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
];
static WEAKSET_PROTO: &[Member] = &[
    Member::with(Key::Name("delete"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("has"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("add"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("toStringTag"), CONFIGURABLE),
];
static WEAKREF_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
];
static WEAKREF_PROTO: &[Member] = &[
    Member::with(Key::Name("deref"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("toStringTag"), CONFIGURABLE),
];
static FINALIZATIONREGISTRY_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
];
static FINALIZATIONREGISTRY_PROTO: &[Member] = &[
    Member::with(Key::Name("register"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("unregister"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("toStringTag"), CONFIGURABLE),
];
static PROMISE_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("resolve"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("reject"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("race"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("all"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("allSettled"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("any"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("withResolvers"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("try"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("species"), ACCESSOR | CONFIGURABLE),
];
static PROMISE_PROTO: &[Member] = &[
    Member::with(Key::Name("finally"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("then"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("catch"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("toStringTag"), CONFIGURABLE),
];
static DATE_STATICS: &[Member] = &[
    Member::with(Key::Name("parse"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("UTC"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("now"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
];
static DATE_PROTO: &[Member] = &[
    Member::with(Key::Name("toString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toISOString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toDateString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toTimeString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toLocaleString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toLocaleDateString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toLocaleTimeString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("valueOf"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getTime"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getFullYear"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getUTCFullYear"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getMonth"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getUTCMonth"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getDate"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getUTCDate"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getDay"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getUTCDay"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getHours"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getUTCHours"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getMinutes"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getUTCMinutes"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getSeconds"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getUTCSeconds"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getMilliseconds"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getUTCMilliseconds"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getTimezoneOffset"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getYear"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setTime"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setMilliseconds"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setUTCMilliseconds"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setSeconds"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setUTCSeconds"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setMinutes"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setUTCMinutes"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setHours"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setUTCHours"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setDate"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setUTCDate"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setMonth"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setUTCMonth"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setFullYear"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setUTCFullYear"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setYear"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toJSON"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toUTCString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toGMTString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toTemporalInstant"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("toPrimitive"), CONFIGURABLE),
];
static REGEXP_STATICS: &[Member] = &[
    Member::with(Key::Name("input"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("$_"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("multiline"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("$*"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("lastMatch"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("$&"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("lastParen"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("$+"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("leftContext"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("$`"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("rightContext"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("$'"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("$1"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("$2"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("$3"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("$4"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("$5"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("$6"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("$7"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("$8"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("$9"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("escape"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("species"), ACCESSOR | CONFIGURABLE),
];
static REGEXP_PROTO: &[Member] = &[
    Member::with(Key::Name("compile"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("exec"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("global"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("dotAll"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("hasIndices"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("ignoreCase"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("multiline"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("sticky"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("unicode"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("unicodeSets"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("source"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("flags"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("test"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("match"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("matchAll"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("replace"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("search"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("split"), WRITABLE | CONFIGURABLE),
];
static ERROR_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("stackTraceLimit"), WRITABLE | ENUMERABLE | CONFIGURABLE),
    Member::with(Key::Name("captureStackTrace"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("isError"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("appendStackTrace"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("prepareStackTrace"), WRITABLE | CONFIGURABLE),
];
static ERROR_PROTO: &[Member] = &[
    Member::with(Key::Name("toString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("name"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("message"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static TYPEERROR_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
];
static TYPEERROR_PROTO: &[Member] = &[
    Member::with(Key::Name("name"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("message"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static RANGEERROR_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
];
static RANGEERROR_PROTO: &[Member] = &[
    Member::with(Key::Name("name"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("message"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static SYNTAXERROR_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
];
static SYNTAXERROR_PROTO: &[Member] = &[
    Member::with(Key::Name("name"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("message"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static REFERENCEERROR_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
];
static REFERENCEERROR_PROTO: &[Member] = &[
    Member::with(Key::Name("name"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("message"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static EVALERROR_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
];
static EVALERROR_PROTO: &[Member] = &[
    Member::with(Key::Name("name"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("message"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static URIERROR_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
];
static URIERROR_PROTO: &[Member] = &[
    Member::with(Key::Name("name"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("message"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static AGGREGATEERROR_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
];
static AGGREGATEERROR_PROTO: &[Member] = &[
    Member::with(Key::Name("name"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("message"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static RESOURCE_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
];
static DISPOSABLE_STACK_PROTO: &[Member] = &[
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("disposed"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("dispose"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("use"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("adopt"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("defer"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("move"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("dispose"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("toStringTag"), CONFIGURABLE),
];
static ASYNC_DISPOSABLE_STACK_PROTO: &[Member] = &[
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("disposed"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("disposeAsync"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("use"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("adopt"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("defer"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("move"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("asyncDispose"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("toStringTag"), CONFIGURABLE),
];
static SUPPRESSEDERROR_PROTO: &[Member] = &[
    Member::with(Key::Name("name"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("message"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static ARRAYBUFFER_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("isView"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("species"), ACCESSOR | CONFIGURABLE),
];
static ARRAYBUFFER_PROTO: &[Member] = &[
    Member::with(Key::Name("slice"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("byteLength"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("resize"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("transfer"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("transferToFixedLength"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("resizable"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("maxByteLength"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("detached"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("toStringTag"), CONFIGURABLE),
];
static SHAREDARRAYBUFFER_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Symbol("species"), ACCESSOR | CONFIGURABLE),
];
static SHAREDARRAYBUFFER_PROTO: &[Member] = &[
    Member::with(Key::Name("slice"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("byteLength"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("grow"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("growable"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("maxByteLength"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("toStringTag"), CONFIGURABLE),
];
static DATAVIEW_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
];
static DATAVIEW_PROTO: &[Member] = &[
    Member::with(Key::Name("getInt8"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getUint8"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getInt16"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getUint16"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getInt32"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getUint32"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getFloat16"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getFloat32"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getFloat64"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getBigInt64"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("getBigUint64"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setInt8"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setUint8"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setInt16"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setUint16"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setInt32"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setUint32"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setFloat16"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setFloat32"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setFloat64"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setBigInt64"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setBigUint64"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("buffer"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("byteOffset"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("byteLength"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("toStringTag"), CONFIGURABLE),
];
static INT8ARRAY_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
];
static INT8ARRAY_PROTO: &[Member] = &[
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static UINT8ARRAY_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
    Member::with(Key::Name("fromBase64"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("fromHex"), WRITABLE | CONFIGURABLE),
];
static UINT8ARRAY_PROTO: &[Member] = &[
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
    Member::with(Key::Name("setFromBase64"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("setFromHex"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toBase64"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toHex"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static UINT8CLAMPEDARRAY_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
];
static UINT8CLAMPEDARRAY_PROTO: &[Member] = &[
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static INT16ARRAY_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
];
static INT16ARRAY_PROTO: &[Member] = &[
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static UINT16ARRAY_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
];
static UINT16ARRAY_PROTO: &[Member] = &[
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static INT32ARRAY_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
];
static INT32ARRAY_PROTO: &[Member] = &[
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static UINT32ARRAY_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
];
static UINT32ARRAY_PROTO: &[Member] = &[
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static FLOAT16ARRAY_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
];
static FLOAT16ARRAY_PROTO: &[Member] = &[
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static FLOAT32ARRAY_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
];
static FLOAT32ARRAY_PROTO: &[Member] = &[
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static FLOAT64ARRAY_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
];
static FLOAT64ARRAY_PROTO: &[Member] = &[
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static BIGINT64ARRAY_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
];
static BIGINT64ARRAY_PROTO: &[Member] = &[
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static BIGUINT64ARRAY_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
];
static BIGUINT64ARRAY_PROTO: &[Member] = &[
    Member::with(Key::Name("BYTES_PER_ELEMENT"), 0),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static STRING_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("fromCharCode"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("fromCodePoint"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("raw"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
];
static STRING_PROTO: &[Member] = &[
    Member::with(Key::Name("length"), 0),
    Member::with(Key::Name("anchor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("big"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("bold"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("blink"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("fixed"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("fontcolor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("fontsize"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("italics"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("link"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("small"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("strike"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("sub"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("sup"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("valueOf"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("charAt"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("charCodeAt"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("codePointAt"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("concat"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("indexOf"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("lastIndexOf"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("replace"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("replaceAll"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("repeat"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("padStart"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("padEnd"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("slice"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("substr"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("at"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("substring"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toLowerCase"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toUpperCase"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("localeCompare"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toLocaleLowerCase"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toLocaleUpperCase"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("trim"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("startsWith"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("endsWith"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("includes"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("match"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("search"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("matchAll"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("split"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("normalize"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("trimStart"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("trimLeft"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("trimEnd"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("trimRight"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("isWellFormed"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toWellFormed"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("iterator"), WRITABLE | CONFIGURABLE),
];
static NUMBER_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("isFinite"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("isNaN"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("isSafeInteger"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("EPSILON"), 0),
    Member::with(Key::Name("MAX_VALUE"), 0),
    Member::with(Key::Name("MIN_VALUE"), 0),
    Member::with(Key::Name("MAX_SAFE_INTEGER"), 0),
    Member::with(Key::Name("MIN_SAFE_INTEGER"), 0),
    Member::with(Key::Name("NEGATIVE_INFINITY"), 0),
    Member::with(Key::Name("POSITIVE_INFINITY"), 0),
    Member::with(Key::Name("NaN"), 0),
    Member::with(Key::Name("parseInt"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("parseFloat"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("isInteger"), WRITABLE | CONFIGURABLE),
];
static NUMBER_PROTO: &[Member] = &[
    Member::with(Key::Name("toLocaleString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("valueOf"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toFixed"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toExponential"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toPrecision"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static BOOLEAN_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
];
static BOOLEAN_PROTO: &[Member] = &[
    Member::with(Key::Name("toString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("valueOf"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
];
static SYMBOL_STATICS: &[Member] = &[
    Member::with(Key::Name("for"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("keyFor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("hasInstance"), 0),
    Member::with(Key::Name("isConcatSpreadable"), 0),
    Member::with(Key::Name("asyncIterator"), 0),
    Member::with(Key::Name("iterator"), 0),
    Member::with(Key::Name("match"), 0),
    Member::with(Key::Name("matchAll"), 0),
    Member::with(Key::Name("replace"), 0),
    Member::with(Key::Name("search"), 0),
    Member::with(Key::Name("species"), 0),
    Member::with(Key::Name("split"), 0),
    Member::with(Key::Name("toPrimitive"), 0),
    Member::with(Key::Name("toStringTag"), 0),
    Member::with(Key::Name("unscopables"), 0),
    Member::with(Key::Name("dispose"), 0),
    Member::with(Key::Name("asyncDispose"), 0),
];
static SYMBOL_PROTO: &[Member] = &[
    Member::with(Key::Name("description"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("toString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("valueOf"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("toPrimitive"), CONFIGURABLE),
    Member::with(Key::Symbol("toStringTag"), CONFIGURABLE),
];
static BIGINT_STATICS: &[Member] = &[
    Member::with(Key::Name("asUintN"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("asIntN"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
];
static BIGINT_PROTO: &[Member] = &[
    Member::with(Key::Name("toString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toLocaleString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("valueOf"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("toStringTag"), CONFIGURABLE),
];
static PROXY_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("revocable"), WRITABLE | CONFIGURABLE),
];
static ITERATOR_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("from"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("concat"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("zip"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("zipKeyed"), WRITABLE | CONFIGURABLE),
];
static ITERATOR_PROTO: &[Member] = &[
    Member::with(Key::Name("constructor"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("toArray"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("forEach"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("some"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("every"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("find"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("reduce"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("map"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("filter"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("take"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("drop"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("flatMap"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("chunks"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("windows"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("includes"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("join"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("iterator"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("toStringTag"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Symbol("dispose"), WRITABLE | CONFIGURABLE),
];
static DOMEXCEPTION_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("INDEX_SIZE_ERR"), ENUMERABLE),
    Member::with(Key::Name("DOMSTRING_SIZE_ERR"), ENUMERABLE),
    Member::with(Key::Name("HIERARCHY_REQUEST_ERR"), ENUMERABLE),
    Member::with(Key::Name("WRONG_DOCUMENT_ERR"), ENUMERABLE),
    Member::with(Key::Name("INVALID_CHARACTER_ERR"), ENUMERABLE),
    Member::with(Key::Name("NO_DATA_ALLOWED_ERR"), ENUMERABLE),
    Member::with(Key::Name("NO_MODIFICATION_ALLOWED_ERR"), ENUMERABLE),
    Member::with(Key::Name("NOT_FOUND_ERR"), ENUMERABLE),
    Member::with(Key::Name("NOT_SUPPORTED_ERR"), ENUMERABLE),
    Member::with(Key::Name("INUSE_ATTRIBUTE_ERR"), ENUMERABLE),
    Member::with(Key::Name("INVALID_STATE_ERR"), ENUMERABLE),
    Member::with(Key::Name("SYNTAX_ERR"), ENUMERABLE),
    Member::with(Key::Name("INVALID_MODIFICATION_ERR"), ENUMERABLE),
    Member::with(Key::Name("NAMESPACE_ERR"), ENUMERABLE),
    Member::with(Key::Name("INVALID_ACCESS_ERR"), ENUMERABLE),
    Member::with(Key::Name("VALIDATION_ERR"), ENUMERABLE),
    Member::with(Key::Name("TYPE_MISMATCH_ERR"), ENUMERABLE),
    Member::with(Key::Name("SECURITY_ERR"), ENUMERABLE),
    Member::with(Key::Name("NETWORK_ERR"), ENUMERABLE),
    Member::with(Key::Name("ABORT_ERR"), ENUMERABLE),
    Member::with(Key::Name("URL_MISMATCH_ERR"), ENUMERABLE),
    Member::with(Key::Name("QUOTA_EXCEEDED_ERR"), ENUMERABLE),
    Member::with(Key::Name("TIMEOUT_ERR"), ENUMERABLE),
    Member::with(Key::Name("INVALID_NODE_TYPE_ERR"), ENUMERABLE),
    Member::with(Key::Name("DATA_CLONE_ERR"), ENUMERABLE),
];
static DOMEXCEPTION_PROTO: &[Member] = &[
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("code"), ACCESSOR | ENUMERABLE | CONFIGURABLE),
    Member::with(Key::Name("name"), ACCESSOR | ENUMERABLE | CONFIGURABLE),
    Member::with(Key::Name("message"), ACCESSOR | ENUMERABLE | CONFIGURABLE),
    Member::with(Key::Name("INDEX_SIZE_ERR"), ENUMERABLE),
    Member::with(Key::Name("DOMSTRING_SIZE_ERR"), ENUMERABLE),
    Member::with(Key::Name("HIERARCHY_REQUEST_ERR"), ENUMERABLE),
    Member::with(Key::Name("WRONG_DOCUMENT_ERR"), ENUMERABLE),
    Member::with(Key::Name("INVALID_CHARACTER_ERR"), ENUMERABLE),
    Member::with(Key::Name("NO_DATA_ALLOWED_ERR"), ENUMERABLE),
    Member::with(Key::Name("NO_MODIFICATION_ALLOWED_ERR"), ENUMERABLE),
    Member::with(Key::Name("NOT_FOUND_ERR"), ENUMERABLE),
    Member::with(Key::Name("NOT_SUPPORTED_ERR"), ENUMERABLE),
    Member::with(Key::Name("INUSE_ATTRIBUTE_ERR"), ENUMERABLE),
    Member::with(Key::Name("INVALID_STATE_ERR"), ENUMERABLE),
    Member::with(Key::Name("SYNTAX_ERR"), ENUMERABLE),
    Member::with(Key::Name("INVALID_MODIFICATION_ERR"), ENUMERABLE),
    Member::with(Key::Name("NAMESPACE_ERR"), ENUMERABLE),
    Member::with(Key::Name("INVALID_ACCESS_ERR"), ENUMERABLE),
    Member::with(Key::Name("VALIDATION_ERR"), ENUMERABLE),
    Member::with(Key::Name("TYPE_MISMATCH_ERR"), ENUMERABLE),
    Member::with(Key::Name("SECURITY_ERR"), ENUMERABLE),
    Member::with(Key::Name("NETWORK_ERR"), ENUMERABLE),
    Member::with(Key::Name("ABORT_ERR"), ENUMERABLE),
    Member::with(Key::Name("URL_MISMATCH_ERR"), ENUMERABLE),
    Member::with(Key::Name("QUOTA_EXCEEDED_ERR"), ENUMERABLE),
    Member::with(Key::Name("TIMEOUT_ERR"), ENUMERABLE),
    Member::with(Key::Name("INVALID_NODE_TYPE_ERR"), ENUMERABLE),
    Member::with(Key::Name("DATA_CLONE_ERR"), ENUMERABLE),
    Member::with(Key::Symbol("toStringTag"), CONFIGURABLE),
];
static TYPEDARRAY_STATICS: &[Member] = &[
    Member::with(Key::Name("length"), CONFIGURABLE),
    Member::with(Key::Name("name"), CONFIGURABLE),
    Member::with(Key::Name("prototype"), 0),
    Member::with(Key::Name("of"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("from"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("species"), ACCESSOR | CONFIGURABLE),
];
static TYPEDARRAY_PROTO: &[Member] = &[
    Member::with(Key::Name("toString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("buffer"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("byteLength"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("byteOffset"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("copyWithin"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("sort"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("every"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("filter"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("entries"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("includes"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("fill"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("find"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("findLast"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("findIndex"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("findLastIndex"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("forEach"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("indexOf"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("join"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("keys"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("lastIndexOf"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("length"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Name("map"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("reduce"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("reduceRight"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("reverse"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("set"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("slice"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("some"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("subarray"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toLocaleString"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toReversed"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("toSorted"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("with"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("at"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("values"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Name("constructor"), WRITABLE | CONFIGURABLE),
    Member::with(Key::Symbol("toStringTag"), ACCESSOR | CONFIGURABLE),
    Member::with(Key::Symbol("iterator"), WRITABLE | CONFIGURABLE),
];

/// Global name, `length`, the constructor's own keys, the prototype's own keys.
type Layout = (&'static str, i64, &'static [Member], &'static [Member]);

static GLOBALS: &[Layout] = &[
    ("Object", 1, OBJECT_STATICS, OBJECT_PROTO),
    ("Function", 1, FUNCTION_STATICS, FUNCTION_PROTO),
    ("Array", 1, ARRAY_STATICS, ARRAY_PROTO),
    ("Map", 0, MAP_STATICS, MAP_PROTO),
    ("Set", 0, SET_STATICS, SET_PROTO),
    ("WeakMap", 0, WEAKMAP_STATICS, WEAKMAP_PROTO),
    ("WeakSet", 0, WEAKSET_STATICS, WEAKSET_PROTO),
    ("WeakRef", 1, WEAKREF_STATICS, WEAKREF_PROTO),
    ("FinalizationRegistry", 1, FINALIZATIONREGISTRY_STATICS, FINALIZATIONREGISTRY_PROTO),
    ("Promise", 1, PROMISE_STATICS, PROMISE_PROTO),
    ("Date", 7, DATE_STATICS, DATE_PROTO),
    ("RegExp", 2, REGEXP_STATICS, REGEXP_PROTO),
    ("Error", 1, ERROR_STATICS, ERROR_PROTO),
    ("TypeError", 1, TYPEERROR_STATICS, TYPEERROR_PROTO),
    ("RangeError", 1, RANGEERROR_STATICS, RANGEERROR_PROTO),
    ("SyntaxError", 1, SYNTAXERROR_STATICS, SYNTAXERROR_PROTO),
    ("ReferenceError", 1, REFERENCEERROR_STATICS, REFERENCEERROR_PROTO),
    ("EvalError", 1, EVALERROR_STATICS, EVALERROR_PROTO),
    ("URIError", 1, URIERROR_STATICS, URIERROR_PROTO),
    ("AggregateError", 2, AGGREGATEERROR_STATICS, AGGREGATEERROR_PROTO),
    ("SuppressedError", 3, RESOURCE_STATICS, SUPPRESSEDERROR_PROTO),
    ("DisposableStack", 0, RESOURCE_STATICS, DISPOSABLE_STACK_PROTO),
    ("AsyncDisposableStack", 0, RESOURCE_STATICS, ASYNC_DISPOSABLE_STACK_PROTO),
    ("ArrayBuffer", 1, ARRAYBUFFER_STATICS, ARRAYBUFFER_PROTO),
    ("SharedArrayBuffer", 1, SHAREDARRAYBUFFER_STATICS, SHAREDARRAYBUFFER_PROTO),
    ("DataView", 1, DATAVIEW_STATICS, DATAVIEW_PROTO),
    ("Int8Array", 3, INT8ARRAY_STATICS, INT8ARRAY_PROTO),
    ("Uint8Array", 3, UINT8ARRAY_STATICS, UINT8ARRAY_PROTO),
    ("Uint8ClampedArray", 3, UINT8CLAMPEDARRAY_STATICS, UINT8CLAMPEDARRAY_PROTO),
    ("Int16Array", 3, INT16ARRAY_STATICS, INT16ARRAY_PROTO),
    ("Uint16Array", 3, UINT16ARRAY_STATICS, UINT16ARRAY_PROTO),
    ("Int32Array", 3, INT32ARRAY_STATICS, INT32ARRAY_PROTO),
    ("Uint32Array", 3, UINT32ARRAY_STATICS, UINT32ARRAY_PROTO),
    ("Float16Array", 3, FLOAT16ARRAY_STATICS, FLOAT16ARRAY_PROTO),
    ("Float32Array", 3, FLOAT32ARRAY_STATICS, FLOAT32ARRAY_PROTO),
    ("Float64Array", 3, FLOAT64ARRAY_STATICS, FLOAT64ARRAY_PROTO),
    ("BigInt64Array", 3, BIGINT64ARRAY_STATICS, BIGINT64ARRAY_PROTO),
    ("BigUint64Array", 3, BIGUINT64ARRAY_STATICS, BIGUINT64ARRAY_PROTO),
    ("String", 1, STRING_STATICS, STRING_PROTO),
    ("Number", 1, NUMBER_STATICS, NUMBER_PROTO),
    ("Boolean", 1, BOOLEAN_STATICS, BOOLEAN_PROTO),
    ("BigInt", 1, BIGINT_STATICS, BIGINT_PROTO),
    ("Proxy", 2, PROXY_STATICS, &[]),
    ("Iterator", 0, ITERATOR_STATICS, ITERATOR_PROTO),
    ("DOMException", 0, DOMEXCEPTION_STATICS, DOMEXCEPTION_PROTO),
];

/// Applies the layouts once every global exists.
pub(super) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    install_error_prototypes(rt, globals)?;
    install_missing_members(rt, globals)?;
    for &(global, length, statics, prototype) in GLOBALS {
        let key = name(rt, global)?;
        let Some(class) = dict::lookup(rt, globals, key)?.and_then(Gc::<Type>::downcast) else { continue };
        let prototype_key = name(rt, "prototype")?;
        let namespace = type_namespace(class);
        let mut dict_prototype = None;
        match dict::lookup(rt, namespace, prototype_key)? {
            // A native class that was its own prototype gets a view instead.
            Some(value) if value == class.value(rt) => {
                dict::delitem(rt, namespace, prototype_key)?;
                slots::type_modified(rt, class, Change::Attribute)?;
            }
            Some(value) => dict_prototype = Gc::<Dict>::downcast(value),
            None => {}
        }
        match dict_prototype {
            Some(storage) => {
                class_prototype::install_builtin(rt, class, global, length, statics, &[])?;
                apply_dict_layout(rt, storage, prototype, class)?;
            }
            None => class_prototype::install_builtin(rt, class, global, length, statics, prototype)?,
        }
    }
    // `%GeneratorFunction%` and its siblings: `length` 1, `name`, a frozen `prototype` (their
    // prototype dict).
    let kinds: Vec<_> = super::dynamic_source::function_kinds(rt).collect();
    for (class, global) in kinds {
        class_prototype::install_builtin(rt, class, global, 1, FUNCTION_STATICS, &[])?;
    }
    install_symbol(rt, globals)?;
    install_typed_array(rt)?;
    super::control::record_prototype_versions(rt);
    Ok(())
}

/// Reorders the JS dict prototype `storage` of `class` by `members`, gives it
/// `constructor`, and sets each member's attributes (keeping x2's kind of property).
fn apply_dict_layout(rt: &mut Rt, storage: Gc<Dict>, members: &'static [Member], class: Gc<Type>) -> PyResult<()> {
    rooted(rt, 2, |rt, roots| {
        let constructor = name(rt, "constructor")?;
        if dict::lookup(rt, storage, constructor)?.is_none() {
            dict::setitem(rt, storage, constructor, class.value(rt))?;
        }
        properties::hide_entries(rt, storage)?;
        for member in members {
            let key = match member.key {
                Key::Name(text) => name(rt, text)?,
                Key::Symbol(text) => super::symbols::well_known(rt, text),
            };
            if key.is_unbound() {
                continue;
            }
            roots.set(0, key);
            let Some(value) = dict::lookup(rt, storage, key)? else { continue };
            roots.set(1, value);
            let current = properties::own(rt, storage, key)?.expect("an own entry");
            // Moving the entry to the end puts the listed keys in order.
            dict::delitem(rt, storage, key)?;
            dict::setitem(rt, storage, key, value)?;
            let kind = current.flags() & ACCESSOR;
            let mut flags = (member.flags & !ACCESSOR) | kind;
            if kind == 0 {
                properties::save(rt, storage, key, current.with_flags(flags))?;
            } else {
                // A builtin prototype's own accessors are intrinsic: they keep its keys
                // version cacheable.
                flags &= !WRITABLE;
                properties::save_intrinsic_accessor(rt, storage, key, current.with_flags(flags))?;
            }
        }
        Ok(())
    })
}

/// `TypeError.prototype` and its siblings: `name`, `message` and `constructor` over
/// `Error.prototype`, which also gets `toString`.
fn install_error_prototypes(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    let prototype_key = name(rt, "prototype")?;
    let key = name(rt, "Error")?;
    let Some(error) = dict::lookup(rt, globals, key)?.and_then(Gc::<Type>::downcast) else { return Ok(()) };
    let Some(error_prototype) = dict::lookup(rt, type_namespace(error), prototype_key)? else { return Ok(()) };
    let error_storage = Gc::<Dict>::downcast(error_prototype).expect("Error.prototype is a dict");
    let to_string = name(rt, "toString")?;
    if dict::lookup(rt, error_storage, to_string)?.is_none()
        && let Some(method) = dict::lookup(rt, type_namespace(error), to_string)?
    {
        dict::setitem(rt, error_storage, to_string, method)?;
    }
    for global in ["TypeError", "RangeError", "SyntaxError", "ReferenceError", "EvalError", "URIError", "SuppressedError"] {
        let key = name(rt, global)?;
        let Some(class) = dict::lookup(rt, globals, key)?.and_then(Gc::<Type>::downcast) else { continue };
        let namespace = type_namespace(class);
        if dict::lookup(rt, namespace, prototype_key)?.is_some() {
            continue;
        }
        let prototype = new_proto_dict_rt(rt, error_prototype)?;
        rooted(rt, 1, |rt, roots| {
            roots.set(0, prototype);
            let storage = Gc::<Dict>::downcast(prototype).expect("a fresh prototype dict");
            let shown = new_str(rt, global)?;
            let name_key = name(rt, "name")?;
            dict::setitem(rt, storage, name_key, shown)?;
            let message = name(rt, "message")?;
            let empty = new_str(rt, "")?;
            dict::setitem(rt, storage, message, empty)?;
            let constructor = name(rt, "constructor")?;
            dict::setitem(rt, storage, constructor, class.value(rt))?;
            dict::setitem(rt, namespace, prototype_key, prototype)?;
            slots::type_modified(rt, class, Change::Attribute)
        })?;
    }
    Ok(())
}

/// `Symbol`: the constructor's statics, and `Symbol.prototype` as the view of the symbol
/// value type.
fn install_symbol(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    let key = name(rt, "Symbol")?;
    let Some(constructor) = dict::lookup(rt, globals, key)?.and_then(Gc::<Type>::downcast) else { return Ok(()) };
    let Some(values) = super::type_rt(rt, &super::JS_SYMBOL_VALUE_TYPE) else { return Ok(()) };
    let constructor_key = name(rt, "constructor")?;
    let class = constructor.value(rt);
    dict::setitem(rt, type_namespace(values), constructor_key, class)?;
    slots::type_modified(rt, values, Change::Attribute)?;
    class_prototype::install_builtin(rt, values, "Symbol", 0, &[], SYMBOL_PROTO)?;
    class_prototype::install_builtin(rt, constructor, "Symbol", 0, SYMBOL_STATICS, &[])?;
    let prototype = class_prototype::prototype_of_class(rt, values)?;
    super::vm_of(rt).set_state(&super::symbols::JS_SYMBOL_PROTO_KEY, prototype);
    class_prototype::set_builtin_prototype(rt, constructor, prototype)
}

/// `%TypedArray%` and `%TypedArray%.prototype`, which each `Kind.prototype` inherits.
fn install_typed_array(rt: &mut Rt) -> PyResult<()> {
    let Some(base) = super::type_rt(rt, &super::buffers::JS_TYPED_ARRAY_TYPE) else { return Ok(()) };
    class_prototype::install_builtin(rt, base, "TypedArray", 0, TYPEDARRAY_STATICS, TYPEDARRAY_PROTO)?;
    let shared = class_prototype::prototype_of_class(rt, base)?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, shared);
        for key in &super::buffers::JS_TYPED_ARRAY_KINDS {
            let Some(kind) = super::type_rt(rt, key) else { continue };
            let prototype = class_prototype::prototype_of_class(rt, kind)?;
            if is_proto_dict(rt, prototype) {
                instance::set_field(rt, prototype, PROTO_FIELD, shared);
            }
        }
        Ok(())
    })
}

/// Members the builtins' own modules do not define: `Array.prototype.length` (0),
/// `Array.prototype[Symbol.unscopables]`, `String.prototype.length` (0) and the
/// `Symbol.toStringTag` of the buffer types, `Symbol.prototype` and `BigInt.prototype`.
fn install_missing_members(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    let length = name(rt, "length")?;
    for (key, unscopables) in [(&super::JS_ARRAY_PROTO_KEY, true), (&super::JS_STRING_PROTO_KEY, false)] {
        let Some(storage) = Gc::<Dict>::exact(super::state_rt(rt, key)) else { continue };
        if dict::lookup(rt, storage, length)?.is_none() {
            dict::setitem(rt, storage, length, super::int_value(0))?;
        }
        let symbol = super::symbols::well_known(rt, "unscopables");
        if !unscopables || symbol.is_unbound() || dict::lookup(rt, storage, symbol)?.is_some() {
            continue;
        }
        let blocked = new_proto_dict_rt(rt, abi::Value::NONE)?;
        rooted(rt, 1, |rt, roots| {
            roots.set(0, blocked);
            let target = Gc::<Dict>::downcast(blocked).expect("a fresh dict");
            for method in [
                "at", "copyWithin", "entries", "fill", "find", "findIndex", "findLast", "findLastIndex", "flat",
                "flatMap", "includes", "keys", "toReversed", "toSorted", "toSpliced", "values",
            ] {
                let key = name(rt, method)?;
                dict::setitem(rt, target, key, abi::Value::TRUE)?;
            }
            dict::setitem(rt, storage, symbol, blocked)
        })?;
    }
    let tag = super::symbols::to_string_tag(rt);
    if !tag.is_unbound() {
        if let Some(values) = super::type_rt(rt, &super::JS_SYMBOL_VALUE_TYPE)
            && dict::lookup(rt, type_namespace(values), tag)?.is_none()
        {
            let shown = new_str(rt, "Symbol")?;
            dict::setitem(rt, type_namespace(values), tag, shown)?;
            slots::type_modified(rt, values, Change::Attribute)?;
        }
        let bigint = super::bigint::prototype(rt);
        if let Some(storage) = Gc::<Dict>::downcast(bigint)
            && dict::lookup(rt, storage, tag)?.is_none()
        {
            let shown = new_str(rt, "BigInt")?;
            dict::setitem(rt, storage, tag, shown)?;
        }
    }
    // The namespace objects' own tags: non-writable, non-enumerable, configurable.
    if !tag.is_unbound() {
        for global in ["JSON", "Math", "Atomics", "Reflect"] {
            let key = name(rt, global)?;
            let Some(namespace) = dict::lookup(rt, globals, key)?.and_then(Gc::<Dict>::downcast) else { continue };
            let shown = new_str(rt, global)?;
            let attributes = properties::Attributes { writable: false, enumerable: false, configurable: true };
            rooted(rt, 1, |rt, roots| {
                roots.set(0, shown);
                properties::install_data(rt, namespace, tag, roots[0], attributes)
            })?;
        }
    }
    for global in ["ArrayBuffer", "SharedArrayBuffer", "DataView"] {
        let key = name(rt, global)?;
        let Some(class) = dict::lookup(rt, globals, key)?.and_then(Gc::<Type>::downcast) else { continue };
        let namespace = type_namespace(class);
        if tag.is_unbound() || dict::lookup(rt, namespace, tag)?.is_some() {
            continue;
        }
        let shown = new_str(rt, global)?;
        dict::setitem(rt, namespace, tag, shown)?;
        slots::type_modified(rt, class, Change::Attribute)?;
    }
    Ok(())
}
