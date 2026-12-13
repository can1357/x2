//! `inspect`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.25; ADR 0217).
//!
//! The module-level statements run in Rust in the source's order: the imports (the lazy
//! `re` and `tokenize` imports stay lazy, from the members file), the `CO_*` constants from
//! `dis.COMPILER_FLAG_NAMES`, the namedtuples (named after this module, as the source's calls
//! name them), the state constants and tables. Every function and class is the source's, in
//! three members files, because some module-level values sit between the classes that need
//! them: `inspect_/members.py` up to `Traceback`, `_FrameInfo` (built on `Traceback._fields`),
//! `inspect_/b/members.py` up to `_ParameterKind`, the `_POSITIONAL_ONLY`, ... aliases of its
//! members, and `inspect_/c/members.py` with `Parameter` and the rest.

use objects::{Gc, PyResult, dict, number, string, tuple};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{
    Data, attr, bind, build, builtin, call, call_kw, import, lookup, members, module_name, reserve,
};

/// The `inspect` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "inspect",
    doc: Some("Get useful information from live Python objects.\n\nThis module encapsulates the interface provided by the internal special\nattributes (co_*, tb_*, etc.) in a friendlier fashion.\nIt also provides some help for examining source code and class layout.\n\nHere are some of the useful functions provided by this module:\n\n    ismodule(), isclass(), ismethod(), ispackage(), isfunction(),\n        isgeneratorfunction(), isgenerator(), istraceback(), isframe(),\n        iscode(), isbuiltin(), isroutine() - check object types\n    getmembers() - get members of an object that satisfy a given condition\n\n    getfile(), getsourcefile(), getsource() - find an object's source code\n    getdoc(), getcomments() - get documentation on an object\n    getmodule() - determine the module that an object came from\n    getclasstree() - arrange classes so as to represent their hierarchy\n\n    getargvalues(), getcallargs() - get info about function arguments\n    getfullargspec() - same, with support for Python 3 features\n    formatargvalues() - format an argument spec\n    getouterframes(), getinnerframes() - get info about frames\n    currentframe() - get the current stack frame\n    stack(), trace() - get info about frames on the stack or in a traceback\n\n    signature() - get a Signature object for the callable\n"),
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 177] = [
    "__author__",
    "__all__",
    "abc",
    "Format",
    "ForwardRef",
    "get_annotations",
    "ast",
    "dis",
    "collections",
    "enum",
    "importlib",
    "itertools",
    "linecache",
    "os",
    "re",
    "sys",
    "tokenize",
    "token",
    "types",
    "functools",
    "builtins",
    "iskeyword",
    "attrgetter",
    "namedtuple",
    "OrderedDict",
    "make_weakref",
    "CO_OPTIMIZED",
    "CO_NEWLOCALS",
    "CO_VARARGS",
    "CO_VARKEYWORDS",
    "CO_NESTED",
    "CO_GENERATOR",
    "CO_NOFREE",
    "CO_COROUTINE",
    "CO_ITERABLE_COROUTINE",
    "CO_ASYNC_GENERATOR",
    "CO_HAS_DOCSTRING",
    "CO_METHOD",
    "TPFLAGS_IS_ABSTRACT",
    "ismodule",
    "isclass",
    "ismethod",
    "ispackage",
    "ismethoddescriptor",
    "isdatadescriptor",
    "ismemberdescriptor",
    "isgetsetdescriptor",
    "isfunction",
    "_has_code_flag",
    "isgeneratorfunction",
    "_is_coroutine_mark",
    "_has_coroutine_mark",
    "markcoroutinefunction",
    "iscoroutinefunction",
    "isasyncgenfunction",
    "isasyncgen",
    "isgenerator",
    "iscoroutine",
    "isawaitable",
    "istraceback",
    "isframe",
    "iscode",
    "isbuiltin",
    "ismethodwrapper",
    "isroutine",
    "isabstract",
    "_getmembers",
    "getmembers",
    "getmembers_static",
    "Attribute",
    "classify_class_attrs",
    "getmro",
    "unwrap",
    "indentsize",
    "_findclass",
    "_finddoc",
    "_getowndoc",
    "getdoc",
    "cleandoc",
    "getfile",
    "getmodulename",
    "getsourcefile",
    "getabsfile",
    "modulesbyfile",
    "_filesbymodname",
    "getmodule",
    "ClassFoundException",
    "findsource",
    "getcomments",
    "EndOfBlock",
    "BlockFinder",
    "getblock",
    "getsourcelines",
    "getsource",
    "walktree",
    "getclasstree",
    "Arguments",
    "getargs",
    "FullArgSpec",
    "getfullargspec",
    "ArgInfo",
    "getargvalues",
    "formatannotation",
    "formatannotationrelativeto",
    "formatargvalues",
    "_missing_arguments",
    "_too_many",
    "getcallargs",
    "ClosureVars",
    "getclosurevars",
    "_Traceback",
    "Traceback",
    "_get_code_position_from_tb",
    "_get_code_position",
    "getframeinfo",
    "getlineno",
    "_FrameInfo",
    "FrameInfo",
    "getouterframes",
    "getinnerframes",
    "currentframe",
    "stack",
    "trace",
    "_sentinel",
    "_static_getmro",
    "_get_dunder_dict_of_class",
    "_check_instance",
    "_check_class",
    "_shadowed_dict_from_weakref_mro_tuple",
    "_shadowed_dict",
    "getattr_static",
    "GEN_CREATED",
    "GEN_RUNNING",
    "GEN_SUSPENDED",
    "GEN_CLOSED",
    "getgeneratorstate",
    "getgeneratorlocals",
    "CORO_CREATED",
    "CORO_RUNNING",
    "CORO_SUSPENDED",
    "CORO_CLOSED",
    "getcoroutinestate",
    "getcoroutinelocals",
    "AGEN_CREATED",
    "AGEN_RUNNING",
    "AGEN_SUSPENDED",
    "AGEN_CLOSED",
    "getasyncgenstate",
    "getasyncgenlocals",
    "_NonUserDefinedCallables",
    "_signature_get_user_defined_method",
    "_signature_get_partial",
    "_signature_bound_method",
    "_signature_is_builtin",
    "_signature_is_functionlike",
    "_signature_strip_non_python_syntax",
    "_signature_fromstr",
    "_signature_from_builtin",
    "_signature_from_function",
    "_descriptor_get",
    "_signature_from_callable",
    "_void",
    "_empty",
    "_ParameterKind",
    "_POSITIONAL_ONLY",
    "_POSITIONAL_OR_KEYWORD",
    "_VAR_POSITIONAL",
    "_KEYWORD_ONLY",
    "_VAR_KEYWORD",
    "Parameter",
    "BoundArguments",
    "Signature",
    "signature",
    "BufferFlags",
    "_get_details_for_cli",
    "_render_details_for_cli",
    "_main",
];

/// `__all__`.
const ALL: [&str; 107] = [
    "AGEN_CLOSED",
    "AGEN_CREATED",
    "AGEN_RUNNING",
    "AGEN_SUSPENDED",
    "ArgInfo",
    "Arguments",
    "Attribute",
    "BlockFinder",
    "BoundArguments",
    "BufferFlags",
    "CORO_CLOSED",
    "CORO_CREATED",
    "CORO_RUNNING",
    "CORO_SUSPENDED",
    "CO_ASYNC_GENERATOR",
    "CO_COROUTINE",
    "CO_GENERATOR",
    "CO_ITERABLE_COROUTINE",
    "CO_NESTED",
    "CO_NEWLOCALS",
    "CO_NOFREE",
    "CO_OPTIMIZED",
    "CO_VARARGS",
    "CO_VARKEYWORDS",
    "CO_HAS_DOCSTRING",
    "CO_METHOD",
    "ClassFoundException",
    "ClosureVars",
    "EndOfBlock",
    "FrameInfo",
    "FullArgSpec",
    "GEN_CLOSED",
    "GEN_CREATED",
    "GEN_RUNNING",
    "GEN_SUSPENDED",
    "Parameter",
    "Signature",
    "TPFLAGS_IS_ABSTRACT",
    "Traceback",
    "classify_class_attrs",
    "cleandoc",
    "currentframe",
    "findsource",
    "formatannotation",
    "formatannotationrelativeto",
    "formatargvalues",
    "get_annotations",
    "getabsfile",
    "getargs",
    "getargvalues",
    "getasyncgenlocals",
    "getasyncgenstate",
    "getattr_static",
    "getblock",
    "getcallargs",
    "getclasstree",
    "getclosurevars",
    "getcomments",
    "getcoroutinelocals",
    "getcoroutinestate",
    "getdoc",
    "getfile",
    "getframeinfo",
    "getfullargspec",
    "getgeneratorlocals",
    "getgeneratorstate",
    "getinnerframes",
    "getlineno",
    "getmembers",
    "getmembers_static",
    "getmodule",
    "getmodulename",
    "getmro",
    "getouterframes",
    "getsource",
    "getsourcefile",
    "getsourcelines",
    "indentsize",
    "isabstract",
    "isasyncgen",
    "isasyncgenfunction",
    "isawaitable",
    "isbuiltin",
    "isclass",
    "iscode",
    "iscoroutine",
    "iscoroutinefunction",
    "isdatadescriptor",
    "isframe",
    "isfunction",
    "isgenerator",
    "isgeneratorfunction",
    "isgetsetdescriptor",
    "ismemberdescriptor",
    "ismethod",
    "ismethoddescriptor",
    "ismethodwrapper",
    "ismodule",
    "ispackage",
    "isroutine",
    "istraceback",
    "markcoroutinefunction",
    "signature",
    "stack",
    "trace",
    "unwrap",
    "walktree",
];

/// The namedtuples the source makes before `Traceback`, in its order: `(name, fields)`.
const NAMEDTUPLES: [(&str, &str); 6] = [
    ("Attribute", "name kind defining_class object"),
    ("Arguments", "args, varargs, varkw"),
    ("FullArgSpec", "args, varargs, varkw, defaults, kwonlyargs, kwonlydefaults, annotations"),
    ("ArgInfo", "args varargs keywords locals"),
    ("ClosureVars", "nonlocals globals builtins unbound"),
    ("_Traceback", "filename lineno function code_context index"),
];

/// The generator, coroutine and async generator state names.
const STATES: [&str; 12] = [
    "GEN_CREATED", "GEN_RUNNING", "GEN_SUSPENDED", "GEN_CLOSED",
    "CORO_CREATED", "CORO_RUNNING", "CORO_SUSPENDED", "CORO_CLOSED",
    "AGEN_CREATED", "AGEN_RUNNING", "AGEN_SUSPENDED", "AGEN_CLOSED",
];

/// `__author__`.
static AUTHOR: Data = Data::Tuple(&[Data::Str("Ka-Ping Yee <ping@lfw.org>"), Data::Str("Yury Selivanov <yselivanov@sprymix.com>")]);

/// Builds `inspect` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    let author = build(vm, &AUTHOR)?;
    bind(vm, namespace, "__author__", author)?;
    let all = super::port::str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    let abc = import(vm, "abc")?;
    bind(vm, namespace, "abc", abc)?;
    // from annotationlib import Format, ForwardRef; from annotationlib import get_annotations
    let annotationlib = import(vm, "annotationlib")?;
    for name in ["Format", "ForwardRef", "get_annotations"] {
        let value = attr(vm, annotationlib, name)?;
        bind(vm, namespace, name, value)?;
    }
    for name in ["ast", "dis"] {
        let module = import(vm, name)?;
        bind(vm, namespace, name, module)?;
    }
    // import collections.abc (binds `collections`)
    import(vm, "collections.abc")?;
    let collections = import(vm, "collections")?;
    bind(vm, namespace, "collections", collections)?;
    let enum_module = import(vm, "enum")?;
    bind(vm, namespace, "enum", enum_module)?;
    // import importlib.machinery (binds `importlib`)
    import(vm, "importlib.machinery")?;
    let importlib = import(vm, "importlib")?;
    bind(vm, namespace, "importlib", importlib)?;
    for name in ["itertools", "linecache", "os", "sys", "token", "types", "functools", "builtins"] {
        let module = import(vm, name)?;
        bind(vm, namespace, name, module)?;
    }
    for (module, name) in [("keyword", "iskeyword"), ("operator", "attrgetter"), ("collections", "namedtuple"), ("collections", "OrderedDict")] {
        let module = import(vm, module)?;
        let value = attr(vm, module, name)?;
        bind(vm, namespace, name, value)?;
    }
    // from _weakref import ref as make_weakref
    let weakref = import(vm, "_weakref")?;
    let make_weakref = attr(vm, weakref, "ref")?;
    bind(vm, namespace, "make_weakref", make_weakref)?;
    // for k, v in dis.COMPILER_FLAG_NAMES.items(): mod_dict["CO_" + v] = k
    let dis = lookup(vm, namespace, "dis")?.expect("bound above");
    let flags = attr(vm, dis, "COMPILER_FLAG_NAMES")?;
    let flags = Gc::<dict::Dict>::downcast(flags).expect("a dict");
    let prefix = string::from_str(&mut vm.rt, "CO_")?;
    let mut cursor = 0;
    while let Some((flag, name)) = dict::next_item(flags, &mut cursor) {
        let key = number::binary_op(&mut vm.rt, number::BinOp::Add, prefix, name)?;
        dict::setitem(&mut vm.rt, namespace, key, flag)?;
    }
    bind(vm, namespace, "TPFLAGS_IS_ABSTRACT", Value::int(1 << 20).expect("a small int"))?;
    // _is_coroutine_mark = object()
    let object = builtin(vm, "object")?;
    let mark = call(vm, object, &[])?;
    bind(vm, namespace, "_is_coroutine_mark", mark)?;
    let namedtuple = lookup(vm, namespace, "namedtuple")?.expect("bound above");
    let module = module_name(vm, namespace)?;
    for (index, (name, fields)) in NAMEDTUPLES.into_iter().enumerate() {
        if index == 1 {
            // modulesbyfile = {}; _filesbymodname = {}
            for table in ["modulesbyfile", "_filesbymodname"] {
                let empty = dict::new(&mut vm.rt)?;
                bind(vm, namespace, table, empty)?;
            }
        }
        let class_name = string::from_str(&mut vm.rt, name)?;
        let field_names = string::from_str(&mut vm.rt, fields)?;
        let made = call_kw(vm, namedtuple, &[class_name, field_names], &[("module", module)])?;
        bind(vm, namespace, name, made)?;
    }
    // _sentinel = object(); _static_getmro = type.__dict__['__mro__'].__get__;
    // _get_dunder_dict_of_class = type.__dict__["__dict__"].__get__
    let sentinel = call(vm, object, &[])?;
    bind(vm, namespace, "_sentinel", sentinel)?;
    for (name, attribute) in [("_static_getmro", "__mro__"), ("_get_dunder_dict_of_class", "__dict__")] {
        let getter = type_getter(vm, attribute)?;
        bind(vm, namespace, name, getter)?;
    }
    for state in STATES {
        let value = objects::intern::intern_static(&mut vm.rt, state)?;
        bind(vm, namespace, state, value)?;
    }
    // _NonUserDefinedCallables = (types.WrapperDescriptorType, types.MethodWrapperType,
    //                             types.ClassMethodDescriptorType, types.BuiltinFunctionType)
    let types = lookup(vm, namespace, "types")?.expect("bound above");
    let callables = abi::rooted(vm, 4, |vm, held| {
        for (index, name) in ["WrapperDescriptorType", "MethodWrapperType", "ClassMethodDescriptorType", "BuiltinFunctionType"]
            .into_iter()
            .enumerate()
        {
            let value = attr(vm, types, name)?;
            held.set(index, value);
        }
        tuple::from_slice(&mut vm.rt, held)
    })?;
    bind(vm, namespace, "_NonUserDefinedCallables", callables)?;
    members::instantiate(vm, target, &members::INSPECT_)?;
    // _FrameInfo = namedtuple('_FrameInfo', ('frame',) + Traceback._fields)
    let traceback = lookup(vm, namespace, "Traceback")?.expect("a member");
    let fields = attr(vm, traceback, "_fields")?;
    let frame = string::from_str(&mut vm.rt, "frame")?;
    let frame = tuple::from_slice(&mut vm.rt, &[frame])?;
    let fields = number::binary_op(&mut vm.rt, number::BinOp::Add, frame, fields)?;
    let class_name = string::from_str(&mut vm.rt, "_FrameInfo")?;
    let frame_info = call_kw(vm, namedtuple, &[class_name, fields], &[("module", module)])?;
    bind(vm, namespace, "_FrameInfo", frame_info)?;
    members::instantiate(vm, target, &members::INSPECT__B)?;
    // _POSITIONAL_ONLY = _ParameterKind.POSITIONAL_ONLY, ...
    let kind = lookup(vm, namespace, "_ParameterKind")?.expect("a member");
    for (alias, member) in [
        ("_POSITIONAL_ONLY", "POSITIONAL_ONLY"),
        ("_POSITIONAL_OR_KEYWORD", "POSITIONAL_OR_KEYWORD"),
        ("_VAR_POSITIONAL", "VAR_POSITIONAL"),
        ("_KEYWORD_ONLY", "KEYWORD_ONLY"),
        ("_VAR_KEYWORD", "VAR_KEYWORD"),
    ] {
        let value = attr(vm, kind, member)?;
        bind(vm, namespace, alias, value)?;
    }
    members::instantiate(vm, target, &members::INSPECT__C)?;
    // if __name__ == "__main__": _main()
    let main_name = string::from_str(&mut vm.rt, "__main__")?;
    if objects::compare::eq(&mut vm.rt, module, main_name)? {
        let main = lookup(vm, namespace, "_main")?.expect("a member");
        call(vm, main, &[])?;
    }
    Ok(())
}

/// `type.__dict__[attribute].__get__`.
fn type_getter(vm: &mut VmThread, attribute: &'static str) -> PyResult<Value> {
    let type_type = builtin(vm, "type")?;
    let class = Gc::<objects::Type>::downcast(type_type).expect("a class");
    let key = objects::intern::intern_static(&mut vm.rt, attribute)?;
    let key = Gc::<objects::string::Str>::exact(key).expect("an interned name");
    let descriptor = objects::mro::own_attribute(class, key).expect("type defines it");
    attr(vm, descriptor, "__get__")
}
