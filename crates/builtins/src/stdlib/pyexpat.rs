//! Native `pyexpat`: a from-scratch, non-validating XML 1.0 and Namespaces parser.
//!
//! It follows XML 1.0 (fifth edition) and expat 2.8.1's observable behaviour, for the
//! unchanged `xml.parsers.expat`, `xml.etree`, `xml.dom.minidom`, `xml.sax`, `plistlib` and
//! `xmlrpc`.

use std::rc::Rc;

use core::cell::RefCell;

use abi::Value;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, call, dict, int, intern, list,
    string, tuple,
};
use vm::VmThread;

mod dtd;
mod engine;
mod errors;
mod parser;
mod scan;
mod text;

pub use parser::{ERROR_TYPE, PARSER_TYPE};

const FEATURES: &[(&str, i64)] = &[
    ("sizeof(XML_Char)", 1),
    ("sizeof(XML_LChar)", 1),
    ("XML_DTD", 0),
    ("XML_CONTEXT_BYTES", 1024),
    ("XML_NS", 0),
    ("XML_BLAP_MAX_AMP", 100),
    ("XML_BLAP_ACT_THRES", 8_388_608),
    ("XML_GE", 0),
    ("XML_AT_MAX_AMP", 100),
    ("XML_AT_ACT_THRES", 67_108_864),
];

const MODEL_CONSTANTS: &[(&str, i64)] = &[
    ("XML_CQUANT_NONE", 0),
    ("XML_CQUANT_OPT", 1),
    ("XML_CQUANT_PLUS", 3),
    ("XML_CQUANT_REP", 2),
    ("XML_CTYPE_ANY", 2),
    ("XML_CTYPE_CHOICE", 5),
    ("XML_CTYPE_EMPTY", 1),
    ("XML_CTYPE_MIXED", 3),
    ("XML_CTYPE_NAME", 4),
    ("XML_CTYPE_SEQ", 6),
];

/// Creates `pyexpat` with its `errors` and `model` submodules.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    if vm.registered_type(&ERROR_TYPE).is_none() {
        let class = exception_class(vm)?;
        vm.register_type(&ERROR_TYPE, class);
    }
    let parser_type = parser::install(vm)?;
    let module = crate::module::new(vm, "pyexpat")?;
    let doc = string::from_str(&mut vm.rt, "Python wrapper for Expat parser.")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    let error = vm
        .registered_type(&ERROR_TYPE)
        .expect("ExpatError")
        .value(&vm.rt);
    crate::module::add(vm, module, "ExpatError", error)?;
    crate::module::add(vm, module, "error", error)?;
    crate::module::add(vm, module, "XMLParserType", parser_type.value(&vm.rt))?;
    let version = string::from_str(&mut vm.rt, "expat_2.9.0")?;
    crate::module::add(vm, module, "EXPAT_VERSION", version)?;
    let version_info = tuple::from_slice(&mut vm.rt, &[small(2), small(9), small(0)])?;
    crate::module::add(vm, module, "version_info", version_info)?;
    let native_encoding = string::from_str(&mut vm.rt, "UTF-8")?;
    crate::module::add(vm, module, "native_encoding", native_encoding)?;
    let features = list::from_slice(&mut vm.rt, &[])?;
    let entries = Gc::<list::List>::exact(features).expect("list");
    for &(name, value) in FEATURES {
        let name = string::from_str(&mut vm.rt, name)?;
        let value = int::from_i64(&mut vm.rt, value)?;
        let pair = tuple::from_slice(&mut vm.rt, &[name, value])?;
        list::append(&mut vm.rt, entries, pair)?;
    }
    crate::module::add(vm, module, "features", features)?;
    for (name, value) in [
        ("XML_PARAM_ENTITY_PARSING_NEVER", 0),
        ("XML_PARAM_ENTITY_PARSING_UNLESS_STANDALONE", 1),
        ("XML_PARAM_ENTITY_PARSING_ALWAYS", 2),
    ] {
        crate::module::add(vm, module, name, small(value))?;
    }
    for function in FUNCTIONS {
        crate::module::native(&mut vm.rt, module, function)?;
    }
    let errors = errors_module(vm)?;
    crate::module::add(vm, module, "errors", errors)?;
    let model = crate::module::new(vm, "pyexpat.model")?;
    let doc = string::from_str(
        &mut vm.rt,
        "Constants used to interpret content model information.",
    )?;
    crate::module::add(vm, model, "__doc__", doc)?;
    for &(name, value) in MODEL_CONSTANTS {
        crate::module::add(vm, model, name, small(value))?;
    }
    crate::module::add(vm, module, "model", model)?;
    Ok(module)
}

const fn small(number: i64) -> Value {
    Value::int(number).expect("small integers are immediate")
}

fn exception_class(vm: &mut VmThread) -> PyResult<Gc<Type>> {
    let base = vm.rt.ty(BuiltinType::Exception).value(&vm.rt);
    let bases = tuple::from_slice(&mut vm.rt, &[base])?;
    let namespace = dict::new(&mut vm.rt)?;
    let entries = Gc::<dict::Dict>::downcast(namespace).expect("namespace");
    let key = intern::intern_static(&mut vm.rt, "__module__")?;
    let module = intern::intern_static(&mut vm.rt, "xml.parsers.expat")?;
    dict::setitem(&mut vm.rt, entries, key, module)?;
    let name = intern::intern_static(&mut vm.rt, "ExpatError")?;
    let metaclass = vm.rt.ty(BuiltinType::Type).value(&vm.rt);
    let class = call::call(
        &mut vm.rt,
        metaclass,
        &[name, bases, namespace],
        Value::NONE,
    )?;
    Ok(Gc::<Type>::downcast(class).expect("exception class"))
}

fn errors_module(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "pyexpat.errors")?;
    let doc = string::from_str(&mut vm.rt, "Constants used to describe error conditions.")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    let codes = dict::new(&mut vm.rt)?;
    let messages = dict::new(&mut vm.rt)?;
    let code_entries = Gc::<dict::Dict>::downcast(codes).expect("dict");
    let message_entries = Gc::<dict::Dict>::downcast(messages).expect("dict");
    for (number, &(name, message)) in errors::ERRORS.iter().enumerate().skip(1) {
        let text = string::from_str(&mut vm.rt, message)?;
        crate::module::set(&mut vm.rt, module, name, text)?;
        let number = small(number as i64);
        dict::setitem(&mut vm.rt, code_entries, text, number)?;
        dict::setitem(&mut vm.rt, message_entries, number, text)?;
    }
    crate::module::add(vm, module, "codes", codes)?;
    crate::module::add(vm, module, "messages", messages)?;
    Ok(module)
}

/// A `str or None` argument of `ParserCreate`.
fn optional_text(rt: &mut Rt, value: Value, name: &str) -> PyResult<Option<String>> {
    if value.is_missing() || value.is_none() {
        return Ok(None);
    }
    match Gc::<string::Str>::downcast(value) {
        Some(text) => Ok(Some(text.to_string())),
        None => Err(rt.raise(
            Exc::TypeError,
            format!(
                "ParserCreate() argument '{name}' must be str or None, not {}",
                rt.type_name(value)
            ),
        )),
    }
}

fn parser_create(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [encoding, separator, intern_dict] = super::socket::bind(
        rt,
        "ParserCreate",
        args,
        names,
        ["encoding", "namespace_separator", "intern"],
        0,
    )?;
    let encoding = optional_text(rt, encoding, "encoding")?;
    let separator = optional_text(rt, separator, "namespace_separator")?;
    if separator
        .as_ref()
        .is_some_and(|text| text.chars().count() > 1)
    {
        return Err(rt.raise(
            Exc::ValueError,
            "namespace_separator must be at most one character, omitted, or None",
        ));
    }
    let intern_dict = if intern_dict.is_missing() {
        dict::new(rt)?
    } else if intern_dict.is_none() || Gc::<dict::Dict>::downcast(intern_dict).is_some() {
        intern_dict
    } else {
        return Err(rt.raise(Exc::TypeError, "intern must be a dictionary"));
    };
    let dtd = Rc::new(RefCell::new(engine::Dtd::new()));
    parser::create(
        rt,
        encoding,
        separator,
        intern_dict,
        dtd,
        engine::Mode::Document,
    )
}

fn error_string(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let number = super::socket::c_int(rt, value)?;
    match u8::try_from(number).ok().and_then(errors::message) {
        Some(message) => string::from_str(rt, message),
        None => Ok(Value::NONE),
    }
}

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("ParserCreate", NativeFn::Keywords(parser_create)).with_doc(
        "ParserCreate($module, /, encoding=None, namespace_separator=None,\n             intern=<unrepresentable>)\n--\n\nReturn a new XML parser object.",
    ),
    MethodDef::method("ErrorString", NativeFn::OneArg(error_string))
        .with_doc("ErrorString($module, code, /)\n--\n\nReturns string error for given number."),
];
