//! `annotationlib`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.25; ADR 0217): the
//! imports, `__all__`, `_sentinel`, `_NAME_ERROR_MSG`, `_SLOTS` (which `ForwardRef`'s and
//! `_Stringifier`'s class bodies read), `_Template` and `_BASE_GET_ANNOTATIONS` are bound in
//! Rust; every function and class is the source's, in `annotationlib_/members.py`.

use objects::{Gc, PyResult, string};
use vm::VmThread;
use vm::import::{LibraryPort, PortModule};

use super::port::{Data, attr, bind, build, builtin, call, import, members, reserve, str_list};

/// The `annotationlib` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "annotationlib",
    doc: Some("Helpers for introspecting and wrapping annotations."),
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 31] = [
    "ast",
    "builtins",
    "enum",
    "keyword",
    "sys",
    "types",
    "__all__",
    "Format",
    "_sentinel",
    "_NAME_ERROR_MSG",
    "_SLOTS",
    "ForwardRef",
    "_Template",
    "_Stringifier",
    "_template_to_ast_constructor",
    "_template_to_ast_literal",
    "_template_to_ast",
    "_StringifierDict",
    "call_evaluate_function",
    "call_annotate_function",
    "_build_closure",
    "_stringify_single",
    "get_annotate_from_class_namespace",
    "get_annotations",
    "type_repr",
    "annotations_to_string",
    "_rewrite_star_unpack",
    "_get_and_call_annotate",
    "_BASE_GET_ANNOTATIONS",
    "_get_dunder_annotations",
    "_ExtraNameFixer",
];

/// `__all__`.
const ALL: [&str; 8] = [
    "Format", "ForwardRef", "call_annotate_function", "call_evaluate_function",
    "get_annotate_from_class_namespace", "get_annotations", "annotations_to_string", "type_repr",
];

/// `_SLOTS`.
static SLOTS: Data = Data::Tuple(&[
    Data::Str("__forward_is_argument__"),
    Data::Str("__forward_is_class__"),
    Data::Str("__forward_module__"),
    Data::Str("__weakref__"),
    Data::Str("__arg__"),
    Data::Str("__globals__"),
    Data::Str("__extra_names__"),
    Data::Str("__code__"),
    Data::Str("__ast_node__"),
    Data::Str("__cell__"),
    Data::Str("__owner__"),
    Data::Str("__stringifier_dict__"),
    Data::Str("__resolved_str_cache__"),
]);

/// Builds `annotationlib` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    for name in ["ast", "builtins", "enum", "keyword", "sys", "types"] {
        let module = import(vm, name)?;
        bind(vm, namespace, name, module)?;
    }
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    // _sentinel = object()
    let object = builtin(vm, "object")?;
    let sentinel = call(vm, object, &[])?;
    bind(vm, namespace, "_sentinel", sentinel)?;
    let message = string::from_str(&mut vm.rt, "name '{name:.200}' is not defined")?;
    bind(vm, namespace, "_NAME_ERROR_MSG", message)?;
    let slots = build(vm, &SLOTS)?;
    bind(vm, namespace, "_SLOTS", slots)?;
    // _Template = type(t"")
    let template = vm.registered_type(&vm::template::TEMPLATE_TYPE).expect("t-strings are set up at start");
    let template = template.value(&vm.rt);
    bind(vm, namespace, "_Template", template)?;
    // _BASE_GET_ANNOTATIONS = type.__dict__["__annotations__"].__get__
    let type_type = builtin(vm, "type")?;
    let type_class = Gc::<objects::Type>::downcast(type_type).expect("a class");
    let key = objects::intern::intern_static(&mut vm.rt, "__annotations__")?;
    let key = Gc::<objects::string::Str>::exact(key).expect("an interned name");
    let descriptor = objects::mro::own_attribute(type_class, key).expect("type defines __annotations__");
    let get = attr(vm, descriptor, "__get__")?;
    bind(vm, namespace, "_BASE_GET_ANNOTATIONS", get)?;
    members::instantiate(vm, target, &members::ANNOTATIONLIB_)
}
