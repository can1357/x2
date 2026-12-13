//! Web platform globals: `btoa`, `atob` and `DOMException`.
//!
//! `btoa`/`atob` are the HTML "forgiving-base64" functions over Latin-1 strings, sharing the
//! byte codecs of the self-hosted `Buffer`. Their failures are `DOMException`s named
//! `InvalidCharacterError`.
//!
//! `DOMException` is an `Error` subclass (WebIDL: its prototype inherits `Error.prototype`)
//! keeping `name` and `message` in two trailing fields; `code` is derived from `name` through
//! the legacy code table. The three are WebIDL attributes, accessors of the prototype, so an
//! instance has no own properties: the type's `__getattribute__` answers them from the
//! fields, after the class's JS prototype chain (a subclass's own accessor shadows them), and
//! its `__setattr__` rejects assignments (a strict-mode write to a getter-only accessor).
//! `DOMException.prototype` is an ordinary object holding those accessors, whose getters
//! reject any other receiver; the class keeps its own `name` (`"DOMException"`).
//! Like every WebIDL interface, the class cannot be called without `new`: `__new__` refuses
//! the exact class, which [`construct`] allocates for `new`.

use abi::{Value, rooted};
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::typeobj::Type;
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, attrs, descr, exceptions, instance,
    tuple, typeops,
};

use super::buffers::{base64_text, forgiving_base64_text};
use super::properties::Attributes;
use super::{
    JS_ERROR_TYPE, arg, class_prototype, int_value, js_to_string, name, new_str, properties, put,
    registered, str_is, symbols, type_error, type_namespace, type_rt, vm_of,
};
use crate::registry::TypeKey;

/// JS `DOMException`.
pub(super) static JS_DOM_EXCEPTION_TYPE: TypeKey = TypeKey::new("js.DOMException");

/// `DOMException` fields follow the inherited exception dictionary.
const NAME: u32 = exceptions::BASE_FIELDS as u32;
const MESSAGE: u32 = NAME + 1;
const FIELDS: u16 = 2;

/// The WebIDL error names table: each name with a legacy code, and that code's constant.
const LEGACY_CODES: [(&str, &str, i64); 22] = [
    ("IndexSizeError", "INDEX_SIZE_ERR", 1),
    ("HierarchyRequestError", "HIERARCHY_REQUEST_ERR", 3),
    ("WrongDocumentError", "WRONG_DOCUMENT_ERR", 4),
    ("InvalidCharacterError", "INVALID_CHARACTER_ERR", 5),
    (
        "NoModificationAllowedError",
        "NO_MODIFICATION_ALLOWED_ERR",
        7,
    ),
    ("NotFoundError", "NOT_FOUND_ERR", 8),
    ("NotSupportedError", "NOT_SUPPORTED_ERR", 9),
    ("InUseAttributeError", "INUSE_ATTRIBUTE_ERR", 10),
    ("InvalidStateError", "INVALID_STATE_ERR", 11),
    ("SyntaxError", "SYNTAX_ERR", 12),
    ("InvalidModificationError", "INVALID_MODIFICATION_ERR", 13),
    ("NamespaceError", "NAMESPACE_ERR", 14),
    ("InvalidAccessError", "INVALID_ACCESS_ERR", 15),
    ("TypeMismatchError", "TYPE_MISMATCH_ERR", 17),
    ("SecurityError", "SECURITY_ERR", 18),
    ("NetworkError", "NETWORK_ERR", 19),
    ("AbortError", "ABORT_ERR", 20),
    ("URLMismatchError", "URL_MISMATCH_ERR", 21),
    ("QuotaExceededError", "QUOTA_EXCEEDED_ERR", 22),
    ("TimeoutError", "TIMEOUT_ERR", 23),
    ("InvalidNodeTypeError", "INVALID_NODE_TYPE_ERR", 24),
    ("DataCloneError", "DATA_CLONE_ERR", 25),
];

/// Legacy constants whose names no longer have an entry in the error names table.
const RETIRED_CODES: [(&str, i64); 3] = [
    ("DOMSTRING_SIZE_ERR", 2),
    ("NO_DATA_ALLOWED_ERR", 6),
    ("VALIDATION_ERR", 16),
];

static GLOBAL_FUNCTIONS: &[MethodDef] = &[
    MethodDef::method(
        "btoa",
        NativeFn::Positional {
            min: 1,
            max: NativeFn::VARARGS,
            f: btoa,
        },
    ).as_intrinsic(objects::Intrinsic::Btoa),
    MethodDef::method(
        "atob",
        NativeFn::Positional {
            min: 1,
            max: NativeFn::VARARGS,
            f: atob,
        },
    ).as_intrinsic(objects::Intrinsic::Atob),
];

static DOM_EXCEPTION_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Positional {
        min: 0,
        max: NativeFn::VARARGS,
        f: dom_new,
    }),
    MethodDef::method(
        "__init__",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: dom_init,
        },
    ),
    MethodDef::method("__getattribute__", NativeFn::OneArg(dom_getattribute)),
    MethodDef::method(
        "__setattr__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: dom_setattr,
        },
    ),
];

/// The getters of the prototype's `name`, `message` and `code` accessors: native prototype
/// functions receiving `this` as their first argument ([`MethodDef::js_receiver`]).
static NAME_GETTER: MethodDef =
    getter_def("get name", |rt, _, args| get_name(rt, args[0])).with_js_receiver();
static MESSAGE_GETTER: MethodDef =
    getter_def("get message", |rt, _, args| get_message(rt, args[0])).with_js_receiver();
static CODE_GETTER: MethodDef =
    getter_def("get code", |rt, _, args| get_code(rt, args[0])).with_js_receiver();

/// The prototype's attribute accessors: enumerable and configurable.
const ACCESSOR: Attributes = Attributes {
    writable: false,
    enumerable: true,
    configurable: true,
};
/// `constructor` and the global binding: writable, configurable, not enumerable.
const HIDDEN: Attributes = Attributes {
    writable: true,
    enumerable: false,
    configurable: true,
};
/// `Symbol.toStringTag`: read-only, configurable, not enumerable.
const TAG: Attributes = Attributes {
    writable: false,
    enumerable: false,
    configurable: true,
};
/// The legacy code constants: enumerable, read-only and non-configurable.
const CONSTANT: Attributes = Attributes {
    writable: false,
    enumerable: true,
    configurable: false,
};

const fn getter_def(
    name: &'static str,
    f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>,
) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 1, max: 1, f })
}

/// Creates `DOMException` and adds it, `btoa` and `atob` to the JS globals. Runs after
/// `Error`, `Error.prototype` and `Symbol` exist.
///
/// `DOMException.prototype` is an ordinary object inheriting `Error.prototype`, holding the
/// enumerable, configurable `name`/`message`/`code` accessors (no setters), `constructor`,
/// `Symbol.toStringTag` and the legacy code constants. The constants are also own properties
/// of the class (enumerable, read-only, non-configurable), as are `name` and `length`; the
/// class keeps the tag too, since instances resolve their properties through it.
///
/// # Errors
/// Allocation and type-creation failures; `SystemError` when a prerequisite is missing.
pub(super) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    let error = registered(rt, &JS_ERROR_TYPE)?;
    let prototype_key = name(rt, "prototype")?;
    let Some(error_prototype) = dict::lookup(rt, type_namespace(error), prototype_key)? else {
        return Err(rt.raise(
            Exc::SystemError,
            "Error.prototype must exist before DOMException",
        ));
    };
    let tag_key = symbols::to_string_tag(rt);
    if tag_key.is_unbound() {
        return Err(rt.raise(Exc::SystemError, "Symbol must exist before DOMException"));
    }
    let mut layout = error.layout();
    layout.fields += FIELDS;
    let ty = super::native_expando::new_type(
        rt,
        &typeops::StaticTypeSpec {
            name: "DOMException",
            module: "js",
            doc: Some("The WebIDL DOMException class."),
            layout,
            flags: TypeFlags::BASE_TYPE,
            methods: DOM_EXCEPTION_METHODS,
        },
        &[error],
    )?;
    vm_of(rt).register_type(&JS_DOM_EXCEPTION_TYPE, ty);
    let namespace = type_namespace(ty);
    let class = ty.value(rt);
    let shown = new_str(rt, "DOMException")?;
    put(rt, namespace, "name", shown)?;
    put(rt, namespace, "length", int_value(0))?;
    dict::setitem(rt, namespace, tag_key, shown)?;

    let prototype = properties::create(rt, error_prototype)?;
    let storage = Gc::<Dict>::downcast(prototype).expect("properties::create returns a dict");
    let constructor_key = name(rt, "constructor")?;
    properties::install_data(rt, storage, constructor_key, class, HIDDEN)?;
    for (key, def) in [
        ("name", &NAME_GETTER),
        ("message", &MESSAGE_GETTER),
        ("code", &CODE_GETTER),
    ] {
        let key = new_str(rt, key)?;
        let getter = descr::new_native_function(rt, def, Value::NONE)?;
        properties::install_accessor(rt, storage, key, getter, Value::UNDEFINED, ACCESSOR)?;
    }
    properties::install_data(rt, storage, tag_key, shown, TAG)?;
    let constants = LEGACY_CODES
        .iter()
        .map(|&(_, constant, code)| (constant, code))
        .chain(RETIRED_CODES);
    for (constant, code) in constants {
        let key = new_str(rt, constant)?;
        properties::install_data(rt, namespace, key, int_value(code), CONSTANT)?;
        properties::install_data(rt, storage, key, int_value(code), CONSTANT)?;
    }
    put(rt, namespace, "prototype", prototype)?;
    let global_key = new_str(rt, "DOMException")?;
    properties::install_data(rt, globals, global_key, class, HIDDEN)?;
    super::add_natives(rt, globals, GLOBAL_FUNCTIONS)
}

/// `new DOMException(...)` when `ctor` is exactly `DOMException` (`None` for any other
/// constructor; a subclass constructs through its own `__new__` and `super`).
///
/// # Errors
/// Allocation failures and the argument conversions of the constructor.
/// Whether [`construct`] constructs `new ty(...)` (`ty` is exactly `DOMException`).
pub(super) fn constructs(rt: &Rt, ty: Gc<Type>) -> bool {
    type_rt(rt, &JS_DOM_EXCEPTION_TYPE) == Some(ty)
}

pub(super) fn construct(rt: &mut Rt, ctor: Value, args: &[Value]) -> PyResult<Option<Value>> {
    let Some(ty) = type_rt(rt, &JS_DOM_EXCEPTION_TYPE) else {
        return Ok(None);
    };
    if ctor != ty.value(rt) {
        return Ok(None);
    }
    let obj = allocate(rt, ty)?;
    dom_init(rt, obj, args)?;
    Ok(Some(obj))
}

/// Whether `value` is a `DOMException` (or an instance of a subclass).
pub(super) fn is_dom_exception(rt: &Rt, value: Value) -> bool {
    super::is_js_instance(rt, value, &JS_DOM_EXCEPTION_TYPE)
}

/// The getter of the prototype attribute `key` (`name`, `message` or `code`); it throws a
/// `TypeError` for a receiver that is not a `DOMException`.
fn attribute_getter(key: Gc<Str>) -> Option<fn(&mut Rt, Value) -> PyResult<Value>> {
    if str_is(key, "name") {
        Some(get_name)
    } else if str_is(key, "message") {
        Some(get_message)
    } else if str_is(key, "code") {
        Some(get_code)
    } else {
        None
    }
}

/// A new `DOMException` with `message` and `name`, ready to be thrown.
///
/// # Errors
/// Allocation failures; `SystemError` when the runtime is not installed.
pub(super) fn new_dom_exception(rt: &mut Rt, message: &str, error_name: &str) -> PyResult<Value> {
    let ty = registered(rt, &JS_DOM_EXCEPTION_TYPE)?;
    rooted(rt, 2, |rt, roots| {
        let obj = allocate(rt, ty)?;
        roots.set(0, obj);
        let message = new_str(rt, message)?;
        roots.set(1, message);
        let error_name = new_str(rt, error_name)?;
        set_fields(rt, obj, message, error_name)?;
        Ok(obj)
    })
}

/// Raises an `InvalidCharacterError` `DOMException`.
fn invalid_character(rt: &mut Rt, message: &str) -> objects::Raised {
    match new_dom_exception(rt, message, "InvalidCharacterError") {
        Ok(exception) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

// ---------------------------------------------------------------------------------------
// btoa and atob.
// ---------------------------------------------------------------------------------------

/// `btoa(data)`: the base64 of a string whose code units are all Latin-1.
fn btoa(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = js_to_string(rt, arg(args, 0))?;
    btoa_string(rt, Gc::<Str>::exact(text).expect("ToString returns a str"))
}

/// `btoa` after ToString. A one-byte string is already the exact byte sequence required;
/// rooting keeps its immutable payload (including append-buffer prefixes) live across
/// allocation of the output.
///
/// # Errors
/// Allocation failure, or `InvalidCharacterError` for a code unit above U+00FF.
pub fn btoa_string(rt: &mut Rt, text: Gc<Str>) -> PyResult<Value> {
    rooted(rt, 1, |rt, roots| {
        roots.set(0, text.value(rt));
        if let Some(bytes) = string::narrow_units(&text) {
            return base64_text(rt, bytes);
        }
        // A wider backing (e.g. from the C API) need not contain a wide character.
        // Astral code points also fail: both of their UTF-16 units exceed U+00FF.
        let bytes: Result<Vec<_>, _> = string::code_points(text).map(u8::try_from).collect();
        let bytes = bytes.map_err(|_| invalid_character(rt, "Invalid character"))?;
        base64_text(rt, &bytes)
    })
}

/// `atob(data)`: the Latin-1 string of the forgiving-base64 decoding of `data`.
fn atob(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = js_to_string(rt, arg(args, 0))?;
    let text = Gc::<Str>::exact(text).expect("ToString returns a str");
    match try_atob_string(rt, text)? {
        Some(decoded) => Ok(decoded),
        None => Err(invalid_character(rt, atob_error(text))),
    }
}

/// Node's message for an input `atob` rejects: `Invalid character` for a character outside
/// the alphabet or a misplaced `=`, else (one digit too many) that it is not correctly
/// encoded.
fn atob_error(text: Gc<Str>) -> &'static str {
    const INVALID: &str = "Invalid character";
    let (mut digits, mut equals) = (0_usize, 0_usize);
    for point in string::code_points(text) {
        match point {
            0x09 | 0x0A | 0x0C | 0x0D | 0x20 => {}
            0x3D => {
                digits += 1;
                equals += 1;
                if equals > 2 {
                    return INVALID;
                }
            }
            _ if char::from_u32(point).is_some_and(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/') => {
                if equals != 0 {
                    return INVALID;
                }
                digits += 1;
            }
            _ => return INVALID,
        }
    }
    let remainder = if digits % 4 == 0 {
        (digits - equals) % 4
    } else if equals != 0 {
        return INVALID;
    } else {
        digits % 4
    };
    if remainder == 1 { "The string to be decoded is not correctly encoded." } else { INVALID }
}

/// `atob` after ToString, decoding validated digits directly into a Latin-1 string.
/// Invalid input returns `None` without allocating: the interpreter constructs the
/// `InvalidCharacterError` and a trace can exit before any observable effect.
///
/// # Errors
/// Allocation failure.
pub fn try_atob_string(rt: &mut Rt, text: Gc<Str>) -> PyResult<Option<Value>> {
    rooted(rt, 1, |rt, roots| {
        roots.set(0, text.value(rt));
        forgiving_base64_text(rt, text)
    })
}

// ---------------------------------------------------------------------------------------
// DOMException.
// ---------------------------------------------------------------------------------------

/// A bare instance of `ty` (no exception arguments): `BaseException`'s allocation, which its
/// `__new__` would refuse to run for a class with a native `__new__` of its own.
fn allocate(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Value> {
    exceptions::construct_allocating(rt, ty, &[])
}

/// `__new__`: calling the exact class without `new` is a `TypeError`.
fn dom_new(rt: &mut Rt, cls: Value, _: &[Value]) -> PyResult<Value> {
    let Some(ty) = Gc::<Type>::downcast(cls) else {
        return Err(type_error(rt, "DOMException.__new__ needs a class"));
    };
    if type_rt(rt, &JS_DOM_EXCEPTION_TYPE).is_some_and(|exact| exact == ty) {
        return Err(type_error(
            rt,
            "Class constructor DOMException cannot be invoked without 'new'",
        ));
    }
    allocate(rt, ty)
}

/// `constructor(message = "", name = "Error")`.
fn dom_init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let message = match arg(args, 0) {
        v if v.is_undefined() => new_str(rt, "")?,
        v => js_to_string(rt, v)?,
    };
    let error_name = match arg(args, 1) {
        v if v.is_undefined() => new_str(rt, "Error")?,
        v => js_to_string(rt, v)?,
    };
    set_fields(rt, this, message, error_name)?;
    Ok(Value::NONE)
}

/// Stores `message` and `name`, and `message` as the Python exception arguments.
fn set_fields(rt: &mut Rt, this: Value, message: Value, error_name: Value) -> PyResult<()> {
    if !is_dom_exception(rt, this) {
        return Err(type_error(
            rt,
            "DOMException constructor called on an incompatible receiver",
        ));
    }
    instance::set_field(rt, this, NAME, error_name);
    instance::set_field(rt, this, MESSAGE, message);
    rooted(rt, 2, |rt, roots| {
        let args = tuple::from_slice(rt, &[message])?;
        roots.set(0, args);
        let key = name(rt, "args")?;
        roots.set(1, key);
        attrs::generic_setattr(rt, this, key, Some(args))
    })
}

/// The field `index` of the `DOMException` `this`; a `TypeError` for any other receiver.
fn field(rt: &mut Rt, this: Value, index: u32) -> PyResult<Value> {
    if !is_dom_exception(rt, this) {
        return Err(type_error(rt, "Illegal invocation"));
    }
    match instance::field(rt, this, index) {
        v if v.is_unbound() => new_str(rt, if index == NAME { "Error" } else { "" }),
        v => Ok(v),
    }
}

fn get_name(rt: &mut Rt, this: Value) -> PyResult<Value> {
    field(rt, this, NAME)
}

fn get_message(rt: &mut Rt, this: Value) -> PyResult<Value> {
    field(rt, this, MESSAGE)
}

/// The legacy code of the instance's `name`, 0 when the name has none.
fn get_code(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let error_name = field(rt, this, NAME)?;
    let code = Gc::<Str>::exact(error_name)
        .and_then(|text| {
            LEGACY_CODES
                .iter()
                .find(|(known, _, _)| str_is(text, known))
        })
        .map_or(0, |&(_, _, code)| code);
    Ok(int_value(code))
}

/// The prototype attribute `key` names, if any.
fn attribute_of(key: Value) -> Option<Gc<Str>> {
    Gc::<Str>::exact(key).filter(|&text| attribute_getter(text).is_some())
}

/// Instances answer `name`, `message` and `code` from their fields; everything else is the
/// generic lookup.
///
/// The WebIDL attributes are accessors of `DOMException.prototype`, so a subclass's own
/// `name`/`message`/`code` member (a JS class body's getter) shadows the fields: the class's
/// JS prototype chain answers first, and the fields only when it has nothing (a reparented
/// prototype, a Python subclass without a view).
fn dom_getattribute(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    if let Some(getter) = Gc::<Str>::exact(key).and_then(attribute_getter) {
        if let Some(value) = class_prototype::instance_lookup(rt, this, key, true)?.flatten() {
            return Ok(value);
        }
        return getter(rt, this);
    }
    if let Some(value) = attrs::generic_getattr(rt, this, key)? {
        return Ok(value);
    }
    let shown = Gc::<Str>::exact(key).map_or_else(String::new, super::rust_text);
    let message = format!("'{}' object has no attribute '{shown}'", rt.type_name(this));
    Err(attrs::attribute_error(rt, this, key, message))
}

/// Assigning a getter-only attribute is a `TypeError` (module code is strict).
fn dom_setattr(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (key, value) = (args[0], args[1]);
    if let Some(text) = attribute_of(key) {
        let shown = super::rust_text(text);
        return Err(type_error(
            rt,
            format_args!("Cannot set property {shown} of #<DOMException> which has only a getter"),
        ));
    }
    attrs::generic_setattr(rt, this, key, Some(value))?;
    Ok(Value::NONE)
}
