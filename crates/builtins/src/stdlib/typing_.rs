//! `typing`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.25; ADR 0217).
//!
//! The module-level statements run in Rust in the source's order, around two members files:
//! first the imports (the lazy `annotationlib` import stays lazy, from the members), `__all__`,
//! `_cleanups`, `_caches` and the tables that classes read while they are made
//! (`EXCLUDED_ATTRIBUTES`, `_PROTO_ALLOWLIST`, `_prohibited`, `_special`), `NoExtraItems`,
//! `Text` and `TYPE_CHECKING`; then `typing_/members.py` (the definitions before
//! `_cleanups.append(_lazy_load_getattr_static.cache_clear)`, which follows, so `_cleanups`
//! keeps the source's order), the type variables (`TypeVar` checks a bound or constraint
//! through `typing._type_check`, a member), `typing_/b/members.py` (the rest, with `type _Func`
//! and the `TypedDict.__mro_entries__` lambda), and last the `copyreg` registrations, the
//! `collections.abc` aliases with their docs, `_NamedTuple` and `_TypedDict`. Values the source
//! creates while its frame runs (the type variables, `NoExtraItems`, the two classes made by
//! `type.__new__`) get `__module__ = 'typing'`, which the source's frame gives them.

use objects::{Gc, PyResult, dict, number, string, tuple};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{Data, attr, bind, build, builtin, call, call_kw, import, lookup, members, module_name, reserve, str_list, take};

/// The `typing` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "typing",
    doc: Some("\nThe typing module: Support for gradual typing as defined by PEP 484 and subsequent PEPs.\n\nAmong other things, the module includes the following:\n* Generic, Protocol, and internal machinery to support generic aliases.\n  All subscripted types like X[int], Union[int, str] are generic aliases.\n* Various \"special forms\" that have unique meanings in type annotations:\n  Any, Never, ClassVar, Self, Concatenate, Unpack, and others.\n* Classes whose instances can be type arguments to generic classes and functions:\n  TypeVar, ParamSpec, TypeVarTuple.\n* Public helper functions: get_type_hints, overload, cast, final, and others.\n* Several protocols to support duck-typing:\n  SupportsFloat, SupportsIndex, SupportsAbs, and others.\n* Special types: NewType, NamedTuple, TypedDict.\n* Deprecated aliases for builtin types and collections.abc ABCs.\n\nAny name not present in __all__ is an implementation detail\nthat may be changed without notice. Use at your own risk!\n"),
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 200] = [
    "abstractmethod",
    "ABCMeta",
    "collections",
    "defaultdict",
    "copyreg",
    "functools",
    "operator",
    "sys",
    "types",
    "GenericAlias",
    "annotationlib",
    "_idfunc",
    "TypeVar",
    "ParamSpec",
    "TypeVarTuple",
    "ParamSpecArgs",
    "ParamSpecKwargs",
    "TypeAliasType",
    "Generic",
    "Union",
    "NoDefault",
    "__all__",
    "_type_convert",
    "_type_check",
    "_is_param_expr",
    "_should_unflatten_callable_args",
    "_type_repr",
    "_collect_type_parameters",
    "_check_generic_specialization",
    "_unpack_args",
    "_deduplicate",
    "_flatten_literal_params",
    "_cleanups",
    "_caches",
    "_tp_cache",
    "_rebuild_generic_alias",
    "_deprecation_warning_for_no_type_params_passed",
    "_eval_type",
    "_Final",
    "_NotIterable",
    "_SpecialForm",
    "_TypedCacheSpecialForm",
    "_TypeFormForm",
    "_AnyMeta",
    "Any",
    "NoReturn",
    "Never",
    "Self",
    "LiteralString",
    "ClassVar",
    "Final",
    "Optional",
    "Literal",
    "TypeAlias",
    "Concatenate",
    "TypeGuard",
    "TypeForm",
    "TypeIs",
    "_make_forward_ref",
    "evaluate_forward_ref",
    "_is_unpacked_typevartuple",
    "_is_typevar_like",
    "_typevar_subst",
    "_typevartuple_prepare_subst",
    "_paramspec_subst",
    "_paramspec_prepare_subst",
    "_generic_class_getitem",
    "_generic_init_subclass",
    "_is_dunder",
    "_BaseGenericAlias",
    "_GenericAlias",
    "_SpecialGenericAlias",
    "_CallableGenericAlias",
    "_CallableType",
    "_TupleType",
    "_UnionGenericAliasMeta",
    "_UnionGenericAlias",
    "_value_and_type_iter",
    "_LiteralGenericAlias",
    "_ConcatenateGenericAlias",
    "Unpack",
    "_UnpackGenericAlias",
    "_TypingEllipsis",
    "_TYPING_INTERNALS",
    "_SPECIAL_NAMES",
    "EXCLUDED_ATTRIBUTES",
    "_get_protocol_attrs",
    "_no_init_or_replace_init",
    "_caller",
    "_allow_reckless_class_checks",
    "_PROTO_ALLOWLIST",
    "_lazy_load_getattr_static",
    "_abc_instancecheck",
    "_abc_subclasscheck",
    "_type_check_issubclass_arg_1",
    "_ProtocolMeta",
    "_proto_hook",
    "Protocol",
    "_AnnotatedAlias",
    "Annotated",
    "runtime_checkable",
    "cast",
    "assert_type",
    "get_type_hints",
    "_add_type_params_to_scope",
    "_strip_annotations",
    "get_origin",
    "get_args",
    "is_typeddict",
    "_ASSERT_NEVER_REPR_MAX_LENGTH",
    "assert_never",
    "no_type_check",
    "_overload_dummy",
    "_overload_registry",
    "overload",
    "get_overloads",
    "clear_overloads",
    "final",
    "disjoint_base",
    "T",
    "KT",
    "VT",
    "T_co",
    "V_co",
    "VT_co",
    "T_contra",
    "CT_co",
    "AnyStr",
    "_alias",
    "Hashable",
    "Awaitable",
    "Coroutine",
    "AsyncIterable",
    "AsyncIterator",
    "Iterable",
    "Iterator",
    "Reversible",
    "Sized",
    "Container",
    "Collection",
    "Callable",
    "AbstractSet",
    "MutableSet",
    "Mapping",
    "MutableMapping",
    "Sequence",
    "MutableSequence",
    "Tuple",
    "List",
    "Deque",
    "Set",
    "FrozenSet",
    "MappingView",
    "KeysView",
    "ItemsView",
    "ValuesView",
    "Dict",
    "DefaultDict",
    "OrderedDict",
    "Counter",
    "ChainMap",
    "Generator",
    "AsyncGenerator",
    "Type",
    "SupportsInt",
    "SupportsFloat",
    "SupportsComplex",
    "SupportsBytes",
    "SupportsIndex",
    "SupportsAbs",
    "SupportsRound",
    "_make_nmtuple",
    "_make_eager_annotate",
    "_prohibited",
    "_special",
    "NamedTupleMeta",
    "NamedTuple",
    "_NamedTuple",
    "_namedtuple_mro_entries",
    "NoExtraItems",
    "_get_typeddict_qualifiers",
    "_TypedDictMeta",
    "TypedDict",
    "_TypedDict",
    "Required",
    "NotRequired",
    "ReadOnly",
    "NewType",
    "Text",
    "TYPE_CHECKING",
    "IO",
    "BinaryIO",
    "TextIO",
    "reveal_type",
    "_IdentityCallable",
    "dataclass_transform",
    "_Func",
    "override",
    "is_protocol",
    "get_protocol_members",
];

/// `__all__`.
const ALL: [&str; 106] = [
    "Annotated",
    "Any",
    "Callable",
    "ClassVar",
    "Concatenate",
    "Final",
    "ForwardRef",
    "Generic",
    "Literal",
    "Optional",
    "ParamSpec",
    "Protocol",
    "Tuple",
    "Type",
    "TypeVar",
    "TypeVarTuple",
    "Union",
    "AbstractSet",
    "Container",
    "ContextManager",
    "Hashable",
    "ItemsView",
    "Iterable",
    "Iterator",
    "KeysView",
    "Mapping",
    "MappingView",
    "MutableMapping",
    "MutableSequence",
    "MutableSet",
    "Sequence",
    "Sized",
    "ValuesView",
    "Awaitable",
    "AsyncIterator",
    "AsyncIterable",
    "Coroutine",
    "Collection",
    "AsyncGenerator",
    "AsyncContextManager",
    "Reversible",
    "SupportsAbs",
    "SupportsBytes",
    "SupportsComplex",
    "SupportsFloat",
    "SupportsIndex",
    "SupportsInt",
    "SupportsRound",
    "ChainMap",
    "Counter",
    "Deque",
    "Dict",
    "DefaultDict",
    "List",
    "OrderedDict",
    "Set",
    "FrozenSet",
    "NamedTuple",
    "TypedDict",
    "Generator",
    "BinaryIO",
    "IO",
    "Match",
    "Pattern",
    "TextIO",
    "AnyStr",
    "assert_type",
    "assert_never",
    "cast",
    "clear_overloads",
    "dataclass_transform",
    "disjoint_base",
    "evaluate_forward_ref",
    "final",
    "get_args",
    "get_origin",
    "get_overloads",
    "get_protocol_members",
    "get_type_hints",
    "is_protocol",
    "is_typeddict",
    "LiteralString",
    "Never",
    "NewType",
    "no_type_check",
    "NoDefault",
    "NoExtraItems",
    "NoReturn",
    "NotRequired",
    "overload",
    "override",
    "ParamSpecArgs",
    "ParamSpecKwargs",
    "ReadOnly",
    "Required",
    "reveal_type",
    "runtime_checkable",
    "Self",
    "Text",
    "TYPE_CHECKING",
    "TypeAlias",
    "TypeForm",
    "TypeGuard",
    "TypeIs",
    "TypeAliasType",
    "Unpack",
];

/// `_typing`'s names the source imports.
const FROM_TYPING: [&str; 10] = [
    "_idfunc", "TypeVar", "ParamSpec", "TypeVarTuple", "ParamSpecArgs", "ParamSpecKwargs", "TypeAliasType", "Generic",
    "Union", "NoDefault",
];

/// `_TYPING_INTERNALS`' and `_SPECIAL_NAMES`' members, in the source's order.
const TYPING_INTERNALS: [&str; 9] = ["__parameters__", "__orig_bases__", "__orig_class__", "_is_protocol", "_is_runtime_protocol", "__protocol_attrs__", "__typing_is_deprecated_inherited_runtime_protocol__", "__non_callable_proto_members__", "__type_params__"];
const SPECIAL_NAMES: [&str; 17] = ["__abstractmethods__", "__annotations__", "__dict__", "__doc__", "__init__", "__module__", "__new__", "__slots__", "__subclasshook__", "__weakref__", "__class_getitem__", "__match_args__", "__static_attributes__", "__firstlineno__", "__annotate__", "__annotate_func__", "__annotations_cache__"];
/// `_prohibited`'s and `_special`'s members, in the source's order.
const PROHIBITED: [&str; 10] = ["__new__", "__init__", "__slots__", "__getnewargs__", "_fields", "_field_defaults", "_make", "_replace", "_asdict", "_source"];
const SPECIAL: [&str; 6] = ["__module__", "__name__", "__annotations__", "__annotate__", "__annotate_func__", "__annotations_cache__"];

/// `_PROTO_ALLOWLIST`.
static PROTO_ALLOWLIST: Data = Data::Dict(&[
        (Data::Str("collections.abc"), Data::List(&[Data::Str("Callable"), Data::Str("Awaitable"), Data::Str("Iterable"), Data::Str("Iterator"), Data::Str("AsyncIterable"), Data::Str("AsyncIterator"), Data::Str("Hashable"), Data::Str("Sized"), Data::Str("Container"), Data::Str("Collection"), Data::Str("Reversible"), Data::Str("Buffer")])),
        (Data::Str("contextlib"), Data::List(&[Data::Str("AbstractContextManager"), Data::Str("AbstractAsyncContextManager")])),
        (Data::Str("io"), Data::List(&[Data::Str("Reader"), Data::Str("Writer")])),
        (Data::Str("os"), Data::List(&[Data::Str("PathLike")])),
]);

/// A type variable the source makes: name, constraints (builtin names), `covariant`,
/// `contravariant`, `bound` (a builtin name).
struct Variable {
    name: &'static str,
    constraints: &'static [&'static str],
    covariant: bool,
    contravariant: bool,
    bound: Option<&'static str>,
}

/// The source's type variables, in its order.
const VARIABLES: [Variable; 9] = [
    Variable { name: "T", constraints: &[], covariant: false, contravariant: false, bound: None },
    Variable { name: "KT", constraints: &[], covariant: false, contravariant: false, bound: None },
    Variable { name: "VT", constraints: &[], covariant: false, contravariant: false, bound: None },
    Variable { name: "T_co", constraints: &[], covariant: true, contravariant: false, bound: None },
    Variable { name: "V_co", constraints: &[], covariant: true, contravariant: false, bound: None },
    Variable { name: "VT_co", constraints: &[], covariant: true, contravariant: false, bound: None },
    Variable { name: "T_contra", constraints: &[], covariant: false, contravariant: true, bound: None },
    Variable { name: "CT_co", constraints: &[], covariant: true, contravariant: false, bound: Some("type") },
    Variable { name: "AnyStr", constraints: &["bytes", "str"], covariant: false, contravariant: false, bound: None },
];

/// A deprecated alias of a `collections.abc` class or builtin: `name = maker(origin, params,
/// inst=..., name=..., defaults=...)`, then `name.__doc__ = doc`.
struct Alias {
    name: &'static str,
    /// `_SpecialGenericAlias` (the source's `_alias`), `_CallableType` or `_TupleType`.
    maker: &'static str,
    /// A dotted name in the module's globals (`collections.abc.Hashable`) or a builtin.
    origin: &'static str,
    params: i64,
    inst: Option<bool>,
    alias: Option<&'static str>,
    /// Dotted names in the module's globals (`types.NoneType`).
    defaults: &'static [&'static str],
    doc: Option<&'static str>,
}

/// The aliases, in the source's order.
const ALIASES: [Alias; 35] = [
    Alias { name: "Hashable", maker: "_SpecialGenericAlias", origin: "collections.abc.Hashable", params: 0, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "Awaitable", maker: "_SpecialGenericAlias", origin: "collections.abc.Awaitable", params: 1, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "Coroutine", maker: "_SpecialGenericAlias", origin: "collections.abc.Coroutine", params: 3, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "AsyncIterable", maker: "_SpecialGenericAlias", origin: "collections.abc.AsyncIterable", params: 1, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "AsyncIterator", maker: "_SpecialGenericAlias", origin: "collections.abc.AsyncIterator", params: 1, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "Iterable", maker: "_SpecialGenericAlias", origin: "collections.abc.Iterable", params: 1, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "Iterator", maker: "_SpecialGenericAlias", origin: "collections.abc.Iterator", params: 1, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "Reversible", maker: "_SpecialGenericAlias", origin: "collections.abc.Reversible", params: 1, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "Sized", maker: "_SpecialGenericAlias", origin: "collections.abc.Sized", params: 0, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "Container", maker: "_SpecialGenericAlias", origin: "collections.abc.Container", params: 1, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "Collection", maker: "_SpecialGenericAlias", origin: "collections.abc.Collection", params: 1, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "Callable", maker: "_CallableType", origin: "collections.abc.Callable", params: 2, inst: None, alias: None, defaults: &[], doc: Some("Deprecated alias to collections.abc.Callable.\n\n    Callable[[int], str] signifies a function that takes a single\n    parameter of type int and returns a str.\n\n    The subscription syntax must always be used with exactly two\n    values: the argument list and the return type.\n    The argument list must be a list of types, a ParamSpec,\n    Concatenate or ellipsis. The return type must be a single type.\n\n    There is no syntax to indicate optional or keyword arguments;\n    such function types are rarely used as callback types.\n    ") },
    Alias { name: "AbstractSet", maker: "_SpecialGenericAlias", origin: "collections.abc.Set", params: 1, inst: None, alias: Some("AbstractSet"), defaults: &[], doc: None },
    Alias { name: "MutableSet", maker: "_SpecialGenericAlias", origin: "collections.abc.MutableSet", params: 1, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "Mapping", maker: "_SpecialGenericAlias", origin: "collections.abc.Mapping", params: 2, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "MutableMapping", maker: "_SpecialGenericAlias", origin: "collections.abc.MutableMapping", params: 2, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "Sequence", maker: "_SpecialGenericAlias", origin: "collections.abc.Sequence", params: 1, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "MutableSequence", maker: "_SpecialGenericAlias", origin: "collections.abc.MutableSequence", params: 1, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "Tuple", maker: "_TupleType", origin: "tuple", params: -1, inst: Some(false), alias: Some("Tuple"), defaults: &[], doc: Some("Deprecated alias to builtins.tuple.\n\n    Tuple[X, Y] is the cross-product type of X and Y.\n\n    Example: Tuple[T1, T2] is a tuple of two elements corresponding\n    to type variables T1 and T2.  Tuple[int, float, str] is a tuple\n    of an int, a float and a string.\n\n    To specify a variable-length tuple of homogeneous type, use Tuple[T, ...].\n    ") },
    Alias { name: "List", maker: "_SpecialGenericAlias", origin: "list", params: 1, inst: Some(false), alias: Some("List"), defaults: &[], doc: None },
    Alias { name: "Deque", maker: "_SpecialGenericAlias", origin: "collections.deque", params: 1, inst: None, alias: Some("Deque"), defaults: &[], doc: None },
    Alias { name: "Set", maker: "_SpecialGenericAlias", origin: "set", params: 1, inst: Some(false), alias: Some("Set"), defaults: &[], doc: None },
    Alias { name: "FrozenSet", maker: "_SpecialGenericAlias", origin: "frozenset", params: 1, inst: Some(false), alias: Some("FrozenSet"), defaults: &[], doc: None },
    Alias { name: "MappingView", maker: "_SpecialGenericAlias", origin: "collections.abc.MappingView", params: 1, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "KeysView", maker: "_SpecialGenericAlias", origin: "collections.abc.KeysView", params: 1, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "ItemsView", maker: "_SpecialGenericAlias", origin: "collections.abc.ItemsView", params: 2, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "ValuesView", maker: "_SpecialGenericAlias", origin: "collections.abc.ValuesView", params: 1, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "Dict", maker: "_SpecialGenericAlias", origin: "dict", params: 2, inst: Some(false), alias: Some("Dict"), defaults: &[], doc: None },
    Alias { name: "DefaultDict", maker: "_SpecialGenericAlias", origin: "collections.defaultdict", params: 2, inst: None, alias: Some("DefaultDict"), defaults: &[], doc: None },
    Alias { name: "OrderedDict", maker: "_SpecialGenericAlias", origin: "collections.OrderedDict", params: 2, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "Counter", maker: "_SpecialGenericAlias", origin: "collections.Counter", params: 1, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "ChainMap", maker: "_SpecialGenericAlias", origin: "collections.ChainMap", params: 2, inst: None, alias: None, defaults: &[], doc: None },
    Alias { name: "Generator", maker: "_SpecialGenericAlias", origin: "collections.abc.Generator", params: 3, inst: None, alias: None, defaults: &["types.NoneType", "types.NoneType"], doc: None },
    Alias { name: "AsyncGenerator", maker: "_SpecialGenericAlias", origin: "collections.abc.AsyncGenerator", params: 2, inst: None, alias: None, defaults: &["types.NoneType"], doc: None },
    Alias { name: "Type", maker: "_SpecialGenericAlias", origin: "type", params: 1, inst: Some(false), alias: Some("Type"), defaults: &[], doc: Some("Deprecated alias to builtins.type.\n\n    builtins.type or typing.Type can be used to annotate class objects.\n    For example, suppose we have the following classes::\n\n        class User: ...  # Abstract base for User classes\n        class BasicUser(User): ...\n        class ProUser(User): ...\n        class TeamUser(User): ...\n\n    And a function that takes a class argument that's a subclass of\n    User and returns an instance of the corresponding class::\n\n        def new_user[U](user_class: type[U]) -> U:\n            user = user_class()\n            # (Here we could write the user object to a database)\n            return user\n\n        joe = new_user(BasicUser)\n\n    At this point the type checker knows that joe has type BasicUser.\n    ") },
];

/// Builds `typing` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    // from abc import abstractmethod, ABCMeta
    let abc = import(vm, "abc")?;
    for name in ["abstractmethod", "ABCMeta"] {
        let value = attr(vm, abc, name)?;
        bind(vm, namespace, name, value)?;
    }
    // import collections; from collections import defaultdict; import collections.abc
    let collections = import(vm, "collections")?;
    bind(vm, namespace, "collections", collections)?;
    let defaultdict = attr(vm, collections, "defaultdict")?;
    bind(vm, namespace, "defaultdict", defaultdict)?;
    import(vm, "collections.abc")?;
    for name in ["copyreg", "functools", "operator", "sys", "types"] {
        let module = import(vm, name)?;
        bind(vm, namespace, name, module)?;
    }
    let types = lookup(vm, namespace, "types")?.expect("bound above");
    let generic_alias = attr(vm, types, "GenericAlias")?;
    bind(vm, namespace, "GenericAlias", generic_alias)?;
    let native = import(vm, "_typing")?;
    for name in FROM_TYPING {
        let value = attr(vm, native, name)?;
        bind(vm, namespace, name, value)?;
    }
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    // _cleanups = []; _caches = {}
    let cleanups = objects::list::from_slice(&mut vm.rt, &[])?;
    bind(vm, namespace, "_cleanups", cleanups)?;
    let caches = dict::new(&mut vm.rt)?;
    bind(vm, namespace, "_caches", caches)?;
    let internals = frozenset(vm, &TYPING_INTERNALS)?;
    bind(vm, namespace, "_TYPING_INTERNALS", internals)?;
    let special_names = frozenset(vm, &SPECIAL_NAMES)?;
    bind(vm, namespace, "_SPECIAL_NAMES", special_names)?;
    // EXCLUDED_ATTRIBUTES = _TYPING_INTERNALS | _SPECIAL_NAMES | {'_MutableMapping__marker'}
    let excluded = number::binary_op(&mut vm.rt, number::BinOp::Or, internals, special_names)?;
    let marker = string::from_str(&mut vm.rt, "_MutableMapping__marker")?;
    let marker = tuple::from_slice(&mut vm.rt, &[marker])?;
    let set_type = builtin(vm, "set")?;
    let marker = call(vm, set_type, &[marker])?;
    let excluded = number::binary_op(&mut vm.rt, number::BinOp::Or, excluded, marker)?;
    bind(vm, namespace, "EXCLUDED_ATTRIBUTES", excluded)?;
    let allowlist = build(vm, &PROTO_ALLOWLIST)?;
    bind(vm, namespace, "_PROTO_ALLOWLIST", allowlist)?;
    // _abc_instancecheck = ABCMeta.__instancecheck__; _abc_subclasscheck = ...
    let abc_meta = lookup(vm, namespace, "ABCMeta")?.expect("bound above");
    for (name, method) in [("_abc_instancecheck", "__instancecheck__"), ("_abc_subclasscheck", "__subclasscheck__")] {
        let value = attr(vm, abc_meta, method)?;
        bind(vm, namespace, name, value)?;
    }
    bind(vm, namespace, "_ASSERT_NEVER_REPR_MAX_LENGTH", Value::int(100).expect("a small int"))?;
    // _overload_registry = defaultdict(functools.partial(defaultdict, dict))
    let functools = lookup(vm, namespace, "functools")?.expect("bound above");
    let partial = attr(vm, functools, "partial")?;
    let dict_type = builtin(vm, "dict")?;
    let factory = call(vm, partial, &[defaultdict, dict_type])?;
    let registry = call(vm, defaultdict, &[factory])?;
    bind(vm, namespace, "_overload_registry", registry)?;
    let module = module_name(vm, namespace)?;
    let prohibited = frozenset(vm, &PROHIBITED)?;
    bind(vm, namespace, "_prohibited", prohibited)?;
    let special = frozenset(vm, &SPECIAL)?;
    bind(vm, namespace, "_special", special)?;
    // NoExtraItems = sentinel("NoExtraItems")
    let sentinel = builtin(vm, "sentinel")?;
    let label = string::from_str(&mut vm.rt, "NoExtraItems")?;
    let no_extra_items = call(vm, sentinel, &[label])?;
    set_module(vm, no_extra_items, module)?;
    bind(vm, namespace, "NoExtraItems", no_extra_items)?;
    let str_type = builtin(vm, "str")?;
    bind(vm, namespace, "Text", str_type)?;
    bind(vm, namespace, "TYPE_CHECKING", Value::FALSE)?;
    members::instantiate(vm, target, &members::TYPING_)?;
    // _cleanups.append(_lazy_load_getattr_static.cache_clear)
    let loader = lookup(vm, namespace, "_lazy_load_getattr_static")?.expect("a member");
    let clear = attr(vm, loader, "cache_clear")?;
    let cleanups = Gc::<objects::list::List>::exact(cleanups).expect("made above");
    objects::list::append(&mut vm.rt, cleanups, clear)?;
    // The type variables follow the definitions they need: `TypeVar` checks a bound or a
    // constraint through `typing._type_check`.
    let type_var = lookup(vm, namespace, "TypeVar")?.expect("bound above");
    for variable in VARIABLES {
        let made = type_variable(vm, type_var, &variable)?;
        set_module(vm, made, module)?;
        bind(vm, namespace, variable.name, made)?;
    }
    members::instantiate(vm, target, &members::TYPING__B)?;
    // copyreg.pickle(ParamSpecArgs, _pickle_psargs); copyreg.pickle(ParamSpecKwargs, ...)
    let copyreg = lookup(vm, namespace, "copyreg")?.expect("bound above");
    let pickle = attr(vm, copyreg, "pickle")?;
    for (class, reducer) in [("ParamSpecArgs", "_pickle_psargs"), ("ParamSpecKwargs", "_pickle_pskwargs")] {
        let class = lookup(vm, namespace, class)?.expect("bound above");
        let reducer = take(vm, namespace, reducer)?.expect("a member");
        call(vm, pickle, &[class, reducer])?;
    }
    // _alias = _SpecialGenericAlias
    let special_alias = lookup(vm, namespace, "_SpecialGenericAlias")?.expect("a member");
    bind(vm, namespace, "_alias", special_alias)?;
    for alias in &ALIASES {
        let made = make_alias(vm, namespace, alias)?;
        bind(vm, namespace, alias.name, made)?;
        if let Some(doc) = alias.doc {
            let doc = string::from_str(&mut vm.rt, doc)?;
            set_attribute(vm, made, "__doc__", doc)?;
        }
    }
    // _NamedTuple = type.__new__(NamedTupleMeta, 'NamedTuple', (), {})
    let named_tuple = bare_class(vm, namespace, module, "NamedTupleMeta", "NamedTuple")?;
    bind(vm, namespace, "_NamedTuple", named_tuple)?;
    // NamedTuple.__mro_entries__ = _namedtuple_mro_entries
    let named_tuple_function = lookup(vm, namespace, "NamedTuple")?.expect("a member");
    let entries = lookup(vm, namespace, "_namedtuple_mro_entries")?.expect("a member");
    set_attribute(vm, named_tuple_function, "__mro_entries__", entries)?;
    // _TypedDict = type.__new__(_TypedDictMeta, 'TypedDict', (), {})
    let typed_dict = bare_class(vm, namespace, module, "_TypedDictMeta", "TypedDict")?;
    bind(vm, namespace, "_TypedDict", typed_dict)
}

/// `frozenset({...})` of `names`, built in the given order as the set display builds it.
fn frozenset(vm: &mut VmThread, names: &[&str]) -> PyResult<Value> {
    let names = str_list(vm, names)?;
    let frozenset = builtin(vm, "frozenset")?;
    call(vm, frozenset, &[names.value(&vm.rt)])
}

/// `TypeVar(name, *constraints, covariant=..., contravariant=..., bound=...)` as the source
/// calls it (only the keywords it passes).
fn type_variable(vm: &mut VmThread, type_var: Value, variable: &Variable) -> PyResult<Value> {
    let arg_count = 1 + variable.constraints.len();
    abi::rooted(vm, arg_count + 1, |vm, held| {
        let name = string::from_str(&mut vm.rt, variable.name)?;
        held.set(0, name);
        for (index, constraint) in variable.constraints.iter().enumerate() {
            let value = builtin(vm, constraint)?;
            held.set(1 + index, value);
        }
        let mut keywords = Vec::with_capacity(3);
        if variable.covariant {
            keywords.push(("covariant", Value::TRUE));
        }
        if variable.contravariant {
            keywords.push(("contravariant", Value::TRUE));
        }
        if let Some(bound) = variable.bound {
            let value = builtin(vm, bound)?;
            held.set(arg_count, value);
            keywords.push(("bound", held[arg_count]));
        }
        call_kw(vm, type_var, &held[..arg_count], &keywords)
    })
}

/// One deprecated alias, made as the source's statement makes it. The origin and the
/// defaults are module globals; the `name` and `defaults` arguments the port makes are held
/// in root slots until the call.
fn make_alias(vm: &mut VmThread, namespace: Gc<dict::Dict>, alias: &Alias) -> PyResult<Value> {
    let maker = lookup(vm, namespace, alias.maker)?.expect("a member");
    let origin = dotted(vm, namespace, alias.origin)?;
    let params = Value::int(alias.params).expect("a small int");
    abi::rooted(vm, 2 + alias.defaults.len(), |vm, held| {
        for (index, default) in alias.defaults.iter().enumerate() {
            let value = dotted(vm, namespace, default)?;
            held.set(2 + index, value);
        }
        if let Some(name) = alias.alias {
            let name = string::from_str(&mut vm.rt, name)?;
            held.set(0, name);
        }
        if !alias.defaults.is_empty() {
            let defaults = tuple::from_slice(&mut vm.rt, &held[2..])?;
            held.set(1, defaults);
        }
        let mut keywords = Vec::with_capacity(3);
        if let Some(inst) = alias.inst {
            keywords.push(("inst", Value::from_bool(inst)));
        }
        if alias.alias.is_some() {
            keywords.push(("name", held[0]));
        }
        if !alias.defaults.is_empty() {
            keywords.push(("defaults", held[1]));
        }
        call_kw(vm, maker, &[origin, params], &keywords)
    })
}

/// `a.b.c` read from the module's globals, or a builtin for an undotted name.
fn dotted(vm: &mut VmThread, namespace: Gc<dict::Dict>, path: &'static str) -> PyResult<Value> {
    let mut parts = path.split('.');
    let first = parts.next().expect("a name");
    let mut value = match first {
        "collections" | "types" => lookup(vm, namespace, first)?.expect("bound above"),
        _ => builtin(vm, first)?,
    };
    for part in parts {
        value = attr(vm, value, part)?;
    }
    Ok(value)
}

/// `type.__new__(meta, name, (), {})` in the module's frame: `__module__` is the module's name.
fn bare_class(vm: &mut VmThread, namespace: Gc<dict::Dict>, module: Value, meta: &'static str, name: &'static str) -> PyResult<Value> {
    let meta = lookup(vm, namespace, meta)?.expect("a member");
    let type_type = builtin(vm, "type")?;
    let new = attr(vm, type_type, "__new__")?;
    let name = string::from_str(&mut vm.rt, name)?;
    let bases = tuple::from_slice(&mut vm.rt, &[])?;
    let body = dict::with_capacity(&mut vm.rt, 1)?;
    let key = objects::intern::intern_static(&mut vm.rt, "__module__")?;
    dict::setitem(&mut vm.rt, body, key, module)?;
    call(vm, new, &[meta, name, bases, body.value(&vm.rt)])
}

/// `__module__` as the source's frame sets it on what the frame makes.
fn set_module(vm: &mut VmThread, object: Value, module: Value) -> PyResult<()> {
    set_attribute(vm, object, "__module__", module)
}

/// `object.name = value`.
fn set_attribute(vm: &mut VmThread, object: Value, name: &'static str, value: Value) -> PyResult<()> {
    let key = objects::intern::intern_static(&mut vm.rt, name)?;
    objects::attribute::setattr(&mut vm.rt, object, key, value)
}
