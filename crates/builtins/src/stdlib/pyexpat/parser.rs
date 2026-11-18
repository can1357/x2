//! The `pyexpat.xmlparser` type: handler slots, settings, `Parse` and event dispatch.

use std::rc::Rc;

use core::cell::{Cell, RefCell};

use abi::Value;
use objects::buffer;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Type, TypeFlags, attribute,
    bytes, call, dict, int, intern, list, native, number, string, tuple, typeops,
};
use vm::{TypeKey, VmThread};

use super::dtd::Model;
use super::engine::{Core, Dtd, Event, HANDLER_NAMES, Handler, Kind, Mode, Options, Step};
use super::errors as code;

/// Registry identity of `pyexpat.xmlparser`.
pub static PARSER_TYPE: TypeKey = TypeKey::new("pyexpat.xmlparser");
/// Registry identity of `xml.parsers.expat.ExpatError`.
pub static ERROR_TYPE: TypeKey = TypeKey::new("xml.parsers.expat.ExpatError");

const HANDLERS: usize = HANDLER_NAMES.len();
const FIELD_INTERN: usize = HANDLERS;
const FIELD_BASE: usize = HANDLERS + 1;
const FIELDS: u16 = HANDLERS as u16 + 2;
const BUFFER_SIZE: usize = 8192;
const READ_SIZE: i64 = 2048;

/// A parser's state; Python values live in the object's fields.
struct Parser {
    core: RefCell<Core>,
    separator: Option<String>,
    ordered: Cell<bool>,
    specified: Cell<bool>,
    prefixes: Cell<bool>,
    buffer: RefCell<Option<String>>,
    buffer_size: Cell<usize>,
    buffer_used: Cell<usize>,
    current: Cell<Option<usize>>,
    error: Cell<Option<(u8, u64, u64, i64)>>,
    aborted: Cell<bool>,
    reparse: Cell<bool>,
    /// A handler is running: `Parse`/`ParseFile` may not reenter (CPython 3.15).
    in_callback: Cell<bool>,
}

// SAFETY: the payload holds no Python values (they live in traced object fields) and owns
// only Rust memory; RefCell borrows are never held across Python code.
unsafe impl native::NativeObject for Parser {}

/// Registers `xmlparser` once per interpreter.
pub(super) fn install(vm: &mut VmThread) -> PyResult<Gc<Type>> {
    if let Some(ty) = vm.registered_type(&PARSER_TYPE) {
        return Ok(ty);
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "xmlparser",
            module: "pyexpat",
            doc: Some("XML parser"),
            layout: native::layout(FIELDS),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: METHODS,
        },
        &[],
    )?;
    vm.register_type(&PARSER_TYPE, ty);
    Ok(ty)
}

const fn vm(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: `pyexpat` entry points run only inside a VmThread, whose Rt is its first field.
    unsafe { VmThread::from_rt(rt) }
}

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    vm(rt).registered_type(key).expect("pyexpat initialized")
}

fn state<'a>(rt: &mut Rt, this: &'a Value) -> PyResult<&'a Parser> {
    native::get::<Parser>(this).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!(
                "descriptor requires a 'pyexpat.xmlparser' object but received a '{}'",
                rt.type_name(*this)
            ),
        )
    })
}

fn field(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this).expect("xmlparser fields").get(index)
}

fn set_field(rt: &Rt, this: Value, index: usize, value: Value) {
    rt.fields(this)
        .expect("xmlparser fields")
        .set(rt, index, value);
}

fn handler(rt: &Rt, this: Value, which: Handler) -> Option<Value> {
    let value = field(rt, this, which as usize);
    (!value.is_none()).then_some(value)
}

/// Creates a parser object (`ParserCreate` and external entity parsers).
pub(super) fn create(
    rt: &mut Rt,
    encoding: Option<String>,
    separator: Option<String>,
    intern: Value,
    dtd: Rc<RefCell<Dtd>>,
    mode: Mode,
) -> PyResult<Value> {
    let ty = registered(rt, &PARSER_TYPE);
    let parser = Parser {
        core: RefCell::new(Core::new(separator.clone(), encoding, dtd, mode)),
        separator,
        ordered: Cell::new(false),
        specified: Cell::new(false),
        prefixes: Cell::new(false),
        buffer: RefCell::new(None),
        buffer_size: Cell::new(BUFFER_SIZE),
        buffer_used: Cell::new(0),
        current: Cell::new(None),
        error: Cell::new(None),
        aborted: Cell::new(false),
        reparse: Cell::new(true),
        in_callback: Cell::new(false),
    };
    let object = native::alloc(rt, ty, parser)?;
    for index in 0..usize::from(FIELDS) {
        set_field(rt, object, index, Value::NONE);
    }
    set_field(rt, object, FIELD_INTERN, intern);
    Ok(object)
}

/// Raises `ExpatError("message: line L, column C")` with `code`, `lineno` and `offset`.
pub(super) fn expat_error(rt: &mut Rt, code: u8, line: u64, column: u64) -> Raised {
    let message = format!(
        "{}: line {line}, column {column}",
        code::message(code).unwrap_or("unknown error")
    );
    raise_error(rt, &message, code, Some((line, column)))
}

fn raise_error(rt: &mut Rt, message: &str, code: u8, position: Option<(u64, u64)>) -> Raised {
    let built = (|| {
        let class = registered(rt, &ERROR_TYPE).value(rt);
        let text = string::from_str(rt, message)?;
        let error = call::call(rt, class, &[text], Value::NONE)?;
        let mut items = vec![("code", i64::from(code))];
        if let Some((line, column)) = position {
            items.push(("offset", column as i64));
            items.push(("lineno", line as i64));
        }
        for (name, number) in items {
            let key = intern::intern_static(rt, name)?;
            let value = int::from_i64(rt, number)?;
            attribute::setattr(rt, error, key, value)?;
        }
        Ok(error)
    })();
    match built {
        Ok(error) => rt.raise_value(error),
        Err(error) => error,
    }
}

fn text(rt: &mut Rt, value: &str) -> PyResult<Value> {
    string::from_str(rt, value)
}

fn optional(rt: &mut Rt, value: Option<&str>) -> PyResult<Value> {
    match value {
        Some(value) => string::from_str(rt, value),
        None => Ok(Value::NONE),
    }
}

const fn small(number: i64) -> Value {
    Value::int(number).expect("small integers are immediate")
}

/// Calls a handler function, marking the parser as inside a callback meanwhile.
fn call_handler(rt: &mut Rt, this: Value, function: Value, args: &[Value]) -> PyResult<Value> {
    let parser = state(rt, &this)?;
    let outer = parser.in_callback.replace(true);
    let result = call::call(rt, function, args, Value::NONE);
    if let Some(parser) = native::get::<Parser>(&this) {
        parser.in_callback.set(outer);
    }
    result
}

/// `RuntimeError` for `Parse`/`ParseFile` called from within a handler.
fn check_not_in_handler(rt: &mut Rt, this: Value, function: &str) -> PyResult<()> {
    if state(rt, &this)?.in_callback.get() {
        return Err(rt.raise(
            Exc::RuntimeError,
            format!("cannot call {function}() from within a handler"),
        ));
    }
    Ok(())
}

/// Calls a handler with the character buffer flushed first.
fn invoke(rt: &mut Rt, this: Value, which: Handler, args: &[Value]) -> PyResult<Value> {
    flush(rt, this)?;
    let Some(function) = handler(rt, this, which) else {
        return Ok(Value::NONE);
    };
    call_handler(rt, this, function, args)
}

/// Delivers buffered character data.
fn flush(rt: &mut Rt, this: Value) -> PyResult<()> {
    let parser = state(rt, &this)?;
    let pending = {
        let mut buffer = parser.buffer.borrow_mut();
        match buffer.as_mut() {
            Some(buffer) if !buffer.is_empty() => core::mem::take(buffer),
            _ => return Ok(()),
        }
    };
    // The pending data is consumed before the callback, which may change buffering or
    // flush again (CPython 3.15: `buffer_used` reads 0 inside the handler).
    parser.buffer_used.set(0);
    match handler(rt, this, Handler::CharacterData) {
        Some(function) => {
            let value = text(rt, &pending)?;
            call_handler(rt, this, function, &[value]).map(|_| ())
        }
        None => Ok(()),
    }
}

fn characters(rt: &mut Rt, this: Value, data: &str) -> PyResult<()> {
    let parser = state(rt, &this)?;
    if parser.buffer.borrow().is_none() {
        let Some(function) = handler(rt, this, Handler::CharacterData) else {
            return Ok(());
        };
        let value = text(rt, data)?;
        return call_handler(rt, this, function, &[value]).map(|_| ());
    }
    let size = parser.buffer_size.get();
    if parser.buffer_used.get() + data.len() > size {
        flush(rt, this)?;
        if handler(rt, this, Handler::CharacterData).is_none() {
            return Ok(());
        }
    }
    // `my_CharacterDataHandler`: the flush's callback may have disabled buffering or changed
    // its size; data that does not fit then goes to the handler directly.
    let size = parser.buffer_size.get();
    let fits = data.len() <= size.saturating_sub(parser.buffer_used.get());
    if parser.buffer.borrow().is_none() || !fits {
        let Some(function) = handler(rt, this, Handler::CharacterData) else {
            return Ok(());
        };
        let value = text(rt, data)?;
        call_handler(rt, this, function, &[value])?;
    } else if let Some(buffer) = parser.buffer.borrow_mut().as_mut() {
        buffer.push_str(data);
        parser
            .buffer_used
            .set(parser.buffer_used.get() + data.len());
    }
    Ok(())
}

fn default(rt: &mut Rt, this: Value, raw: &str) -> PyResult<()> {
    let which = if handler(rt, this, Handler::Default).is_some() {
        Handler::Default
    } else if handler(rt, this, Handler::DefaultExpand).is_some() {
        Handler::DefaultExpand
    } else {
        return Ok(());
    };
    let value = text(rt, raw)?;
    invoke(rt, this, which, &[value]).map(|_| ())
}

fn model(rt: &mut Rt, model: &Model) -> PyResult<Value> {
    rt.check_native_stack(" in conv_content_model")?;
    let (kind, quant, name, children): (i64, i64, Option<&str>, Vec<&Model>) = match model {
        Model::Empty => (1, 0, None, Vec::new()),
        Model::Any => (2, 0, None, Vec::new()),
        Model::Mixed(names, quant) => {
            let items = list::from_slice(rt, &[])?;
            let entries = Gc::<list::List>::exact(items).expect("list");
            for name in names {
                let name = text(rt, name)?;
                let empty = tuple::from_slice(rt, &[])?;
                let child = tuple::from_slice(rt, &[small(4), small(0), name, empty])?;
                list::append(rt, entries, child)?;
            }
            let children = to_tuple(rt, items)?;
            return tuple::from_slice(rt, &[small(3), small(*quant as i64), Value::NONE, children]);
        }
        Model::Name(name, quant) => (4, *quant as i64, Some(name), Vec::new()),
        Model::Choice(children, quant) => (5, *quant as i64, None, children.iter().collect()),
        Model::Seq(children, quant) => (6, *quant as i64, None, children.iter().collect()),
    };
    let items = list::from_slice(rt, &[])?;
    let entries = Gc::<list::List>::exact(items).expect("list");
    for child in children {
        let child = self::model(rt, child)?;
        list::append(rt, entries, child)?;
    }
    let children = to_tuple(rt, items)?;
    let name = optional(rt, name)?;
    tuple::from_slice(rt, &[small(kind), small(quant), name, children])
}

fn to_tuple(rt: &mut Rt, items: Value) -> PyResult<Value> {
    let class = rt.ty(BuiltinType::Tuple).value(rt);
    call::call(rt, class, &[items], Value::NONE)
}

/// The C `long` a `NotStandalone`/`ExternalEntityRef` handler returned; a conversion
/// failure carries CPython 3.15's `invalid '<name>' event handler return value` note.
fn status(rt: &mut Rt, result: Value, name: &'static str) -> PyResult<i64> {
    let converted = number::index(rt, result).and_then(|result| {
        int::to_i64(result).ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C long",
            )
        })
    });
    converted.map_err(|_| {
        crate::stdlib::json::add_note(rt, |_| {
            Ok(format!("invalid '{name}' event handler return value"))
        })
    })
}

/// Dispatches one event; `Ok(Some(code))` when a handler's status fails the parse.
fn dispatch(rt: &mut Rt, this: Value, event: Event) -> PyResult<Option<u8>> {
    let parser = state(rt, &this)?;
    parser.current.set(Some(event.at));
    let specific = |which: Handler, rt: &Rt| handler(rt, this, which).is_some();
    let fallback = |rt: &mut Rt, raw: &Option<String>| match raw {
        Some(raw) => default(rt, this, raw),
        None => Ok(()),
    };
    match event.kind {
        Kind::Default => {
            if !event.unless.iter().any(|&which| specific(which, rt)) {
                fallback(rt, &event.raw)?;
            }
        }
        Kind::Characters(data) => {
            if specific(Handler::CharacterData, rt) {
                characters(rt, this, &data)?;
            } else {
                fallback(rt, &event.raw)?;
            }
        }
        Kind::StartElement {
            name,
            attributes,
            specified,
        } => {
            if !specific(Handler::StartElement, rt) {
                return fallback(rt, &event.raw).map(|()| None);
            }
            let count = if parser.specified.get() {
                specified
            } else {
                attributes.len()
            };
            let name = text(rt, &name)?;
            let attrs = if parser.ordered.get() {
                let items = list::from_slice(rt, &[])?;
                let entries = Gc::<list::List>::exact(items).expect("list");
                for (key, value) in &attributes[..count] {
                    let key = text(rt, key)?;
                    list::append(rt, entries, key)?;
                    let value = text(rt, value)?;
                    list::append(rt, entries, value)?;
                }
                items
            } else {
                let items = dict::new(rt)?;
                let entries = Gc::<dict::Dict>::downcast(items).expect("dict");
                for (key, value) in &attributes[..count] {
                    let key = text(rt, key)?;
                    let value = text(rt, value)?;
                    dict::setitem(rt, entries, key, value)?;
                }
                items
            };
            invoke(rt, this, Handler::StartElement, &[name, attrs])?;
        }
        Kind::EndElement { name } => {
            if specific(Handler::EndElement, rt) {
                let name = text(rt, &name)?;
                invoke(rt, this, Handler::EndElement, &[name])?;
            } else {
                fallback(rt, &event.raw)?;
            }
        }
        Kind::StartNamespace { prefix, uri } => {
            if specific(Handler::StartNamespaceDecl, rt) {
                let prefix = optional(rt, prefix.as_deref())?;
                let uri = optional(rt, uri.as_deref())?;
                invoke(rt, this, Handler::StartNamespaceDecl, &[prefix, uri])?;
            }
        }
        Kind::EndNamespace { prefix } => {
            if specific(Handler::EndNamespaceDecl, rt) {
                let prefix = optional(rt, prefix.as_deref())?;
                invoke(rt, this, Handler::EndNamespaceDecl, &[prefix])?;
            }
        }
        Kind::Pi { target, data } => {
            if specific(Handler::ProcessingInstruction, rt) {
                let target = text(rt, &target)?;
                let data = text(rt, &data)?;
                invoke(rt, this, Handler::ProcessingInstruction, &[target, data])?;
            } else {
                fallback(rt, &event.raw)?;
            }
        }
        Kind::Comment(data) => {
            if specific(Handler::Comment, rt) {
                let data = text(rt, &data)?;
                invoke(rt, this, Handler::Comment, &[data])?;
            } else {
                fallback(rt, &event.raw)?;
            }
        }
        Kind::StartCdata => {
            if specific(Handler::StartCdataSection, rt) {
                invoke(rt, this, Handler::StartCdataSection, &[])?;
            } else {
                fallback(rt, &event.raw)?;
            }
        }
        Kind::EndCdata => {
            if specific(Handler::EndCdataSection, rt) {
                invoke(rt, this, Handler::EndCdataSection, &[])?;
            } else {
                fallback(rt, &event.raw)?;
            }
        }
        Kind::XmlDecl {
            version,
            encoding,
            standalone,
        } => {
            if specific(Handler::XmlDecl, rt) {
                let version = optional(rt, version.as_deref())?;
                let encoding = optional(rt, encoding.as_deref())?;
                invoke(
                    rt,
                    this,
                    Handler::XmlDecl,
                    &[version, encoding, small(i64::from(standalone))],
                )?;
            } else {
                fallback(rt, &event.raw)?;
            }
        }
        Kind::StartDoctype {
            name,
            system,
            public,
            internal,
        } => {
            if specific(Handler::StartDoctypeDecl, rt) {
                let name = text(rt, &name)?;
                let system = optional(rt, system.as_deref())?;
                let public = optional(rt, public.as_deref())?;
                invoke(
                    rt,
                    this,
                    Handler::StartDoctypeDecl,
                    &[name, system, public, small(i64::from(internal))],
                )?;
            }
        }
        Kind::EndDoctype => {
            if specific(Handler::EndDoctypeDecl, rt) {
                invoke(rt, this, Handler::EndDoctypeDecl, &[])?;
            }
        }
        Kind::EntityDecl {
            name,
            parameter,
            value,
            system,
            public,
            notation,
        } => {
            let unparsed = notation.is_some() && specific(Handler::UnparsedEntityDecl, rt);
            if specific(Handler::EntityDecl, rt) && !unparsed {
                let name = text(rt, &name)?;
                let value = optional(rt, value.as_deref())?;
                let base = field(rt, this, FIELD_BASE);
                let system = optional(rt, system.as_deref())?;
                let public = optional(rt, public.as_deref())?;
                let notation = optional(rt, notation.as_deref())?;
                invoke(
                    rt,
                    this,
                    Handler::EntityDecl,
                    &[
                        name,
                        small(i64::from(parameter)),
                        value,
                        base,
                        system,
                        public,
                        notation,
                    ],
                )?;
            }
        }
        Kind::UnparsedEntityDecl {
            name,
            system,
            public,
            notation,
        } => {
            if specific(Handler::UnparsedEntityDecl, rt) {
                let name = text(rt, &name)?;
                let base = field(rt, this, FIELD_BASE);
                let system = optional(rt, system.as_deref())?;
                let public = optional(rt, public.as_deref())?;
                let notation = text(rt, &notation)?;
                invoke(
                    rt,
                    this,
                    Handler::UnparsedEntityDecl,
                    &[name, base, system, public, notation],
                )?;
            }
        }
        Kind::NotationDecl {
            name,
            system,
            public,
        } => {
            if specific(Handler::NotationDecl, rt) {
                let name = text(rt, &name)?;
                let base = field(rt, this, FIELD_BASE);
                let system = optional(rt, system.as_deref())?;
                let public = optional(rt, public.as_deref())?;
                invoke(
                    rt,
                    this,
                    Handler::NotationDecl,
                    &[name, base, system, public],
                )?;
            }
        }
        Kind::ElementDecl { name, model } => {
            if specific(Handler::ElementDecl, rt) {
                let name = text(rt, &name)?;
                let model = self::model(rt, &model)?;
                invoke(rt, this, Handler::ElementDecl, &[name, model])?;
            }
        }
        Kind::AttlistDecl {
            element,
            attribute,
            kind,
            default,
            required,
        } => {
            if specific(Handler::AttlistDecl, rt) {
                let element = text(rt, &element)?;
                let attribute = text(rt, &attribute)?;
                let kind = text(rt, &kind)?;
                let default = optional(rt, default.as_deref())?;
                invoke(
                    rt,
                    this,
                    Handler::AttlistDecl,
                    &[
                        element,
                        attribute,
                        kind,
                        default,
                        small(i64::from(required)),
                    ],
                )?;
            }
        }
        Kind::SkippedEntity { name, parameter } => {
            if specific(Handler::SkippedEntity, rt) {
                let name = text(rt, &name)?;
                invoke(
                    rt,
                    this,
                    Handler::SkippedEntity,
                    &[name, small(i64::from(parameter))],
                )?;
            } else {
                fallback(rt, &event.raw)?;
            }
        }
        Kind::NotStandalone => {
            if specific(Handler::NotStandalone, rt) {
                let result = invoke(rt, this, Handler::NotStandalone, &[])?;
                if status(rt, result, "NotStandalone")? == 0 {
                    return Ok(Some(code::NOT_STANDALONE));
                }
            }
        }
        Kind::ExternalEntityRef {
            context,
            system,
            public,
        } => {
            if specific(Handler::ExternalEntityRef, rt) {
                let context = optional(rt, context.as_deref())?;
                let base = field(rt, this, FIELD_BASE);
                let system = optional(rt, system.as_deref())?;
                let public = optional(rt, public.as_deref())?;
                let result = invoke(
                    rt,
                    this,
                    Handler::ExternalEntityRef,
                    &[context, base, system, public],
                )?;
                if status(rt, result, "ExternalEntityRef")? == 0 {
                    return Ok(Some(code::EXTERNAL_ENTITY_HANDLING));
                }
            } else {
                fallback(rt, &event.raw)?;
            }
        }
    }
    Ok(None)
}

/// Records a parse error at character `at` and raises it.
fn record_error(rt: &mut Rt, this: Value, code: u8, at: usize) -> Raised {
    let parser = match state(rt, &this) {
        Ok(parser) => parser,
        Err(error) => return error,
    };
    let (line, column, byte) = parser.core.borrow_mut().locate(at);
    parser.error.set(Some((code, line, column, byte)));
    expat_error(rt, code, line, column)
}

/// Feeds data and runs the engine, dispatching events.
fn parse(rt: &mut Rt, this: Value, data: &[u8], fin: bool) -> PyResult<Value> {
    let parser = state(rt, &this)?;
    if let Some((code, line, column, _)) = parser.error.get() {
        return Err(expat_error(rt, code, line, column));
    }
    let finished = parser.core.borrow().finished;
    if parser.aborted.get() || finished {
        let at = parser.core.borrow().processed();
        let (line, column, _) = parser.core.borrow_mut().locate(at);
        return Err(expat_error(rt, code::FINISHED, line, column));
    }
    let (before, defer) = {
        let mut core = parser.core.borrow_mut();
        core.deferral = parser.reparse.get();
        core.feed(data, fin);
        (core.position(), core.defers(data.len()))
    };
    if !defer {
        let result = run(rt, this, parser);
        parser.current.set(None);
        if result.is_err() {
            return result.map(|()| Value::NONE);
        }
        parser.core.borrow_mut().mark_progress(before);
    }
    flush(rt, this)?;
    parser.core.borrow_mut().compact();
    Ok(small(1))
}

fn run(rt: &mut Rt, this: Value, parser: &Parser) -> PyResult<()> {
    loop {
        loop {
            let event = parser.core.borrow_mut().events.pop_front();
            let Some(event) = event else {
                break;
            };
            let at = event.at;
            match dispatch(rt, this, event) {
                Ok(None) => {}
                Ok(Some(code)) => {
                    parser.core.borrow_mut().events.clear();
                    return Err(record_error(rt, this, code, at));
                }
                Err(error) => {
                    parser.aborted.set(true);
                    parser.core.borrow_mut().events.clear();
                    return Err(error);
                }
            }
        }
        let options = Options {
            expand_internal: handler(rt, this, Handler::Default).is_none(),
            namespace_prefixes: parser.prefixes.get(),
        };
        let step = parser.core.borrow_mut().step(&options);
        match step {
            Step::Progress => {}
            Step::Blocked | Step::Finished => {
                if parser.core.borrow().events.is_empty() {
                    return Ok(());
                }
            }
            Step::Encoding(name) => {
                let table = encoding_table(rt, &name)?;
                if expat_accepts(&table) {
                    parser.core.borrow_mut().resolve_encoding(table);
                } else {
                    parser.core.borrow_mut().reject_encoding();
                }
            }
            Step::Failed => {
                let pending: Vec<Event> = parser.core.borrow_mut().events.drain(..).collect();
                for event in pending {
                    dispatch(rt, this, event)?;
                }
                let (code, at) = parser.core.borrow().failure.expect("failure");
                flush(rt, this)?;
                return Err(record_error(rt, this, code, at));
            }
        }
    }
}

/// A one-byte decoding table from Python's codecs, as CPython's unknown-encoding handler.
fn encoding_table(rt: &mut Rt, name: &str) -> PyResult<Box<[Option<char>; 256]>> {
    let all: Vec<u8> = (0..=255).collect();
    let data = bytes::from_bytes(rt, &all)?;
    let encoding = string::from_str(rt, name)?;
    let errors = string::from_str(rt, "replace")?;
    let decoded = crate::io::call_method(rt, data, "decode", &[encoding, errors])?;
    let Some(decoded) = Gc::<string::Str>::downcast(decoded) else {
        return Err(rt.raise(Exc::TypeError, "decoder did not return a str"));
    };
    let points: Vec<u32> = string::code_points(decoded).collect();
    if points.len() != 256 {
        return Err(rt.raise(Exc::ValueError, "multi-byte encodings are not supported"));
    }
    let mut table = Box::new([None; 256]);
    for (slot, point) in table.iter_mut().zip(points) {
        *slot = char::from_u32(point).filter(|&c| c != '\u{FFFD}');
    }
    Ok(table)
}

/// libexpat's `XmlInitUnknownEncoding` check of a one-byte codec table: each ASCII character
/// XML gives a meaning to (all below 0x80 except the controls, `$`, `@`, backslash, `^`, the
/// backquote, `{`, `}`, `~` and DEL) must be decoded from its own byte and from no other, and
/// no byte may decode beyond the BMP.
fn expat_accepts(table: &[Option<char>; 256]) -> bool {
    let significant = |c: u32| {
        c < 0x80
            && !matches!(
                c,
                0x00..=0x08 | 0x0B | 0x0C | 0x0E..=0x1F | 0x24 | 0x40 | 0x5C | 0x5E | 0x60
                    | 0x7B | 0x7D..=0x7F
            )
    };
    table.iter().enumerate().all(|(byte, decoded)| {
        let byte = byte as u32;
        match decoded.map(u32::from) {
            None => !significant(byte),
            Some(c) => {
                (!significant(byte) || c == byte) && (!significant(c) || c == byte) && c <= 0xFFFF
            }
        }
    })
}

fn parse_method(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    state(rt, &this)?;
    let fin = match args.get(1) {
        Some(&flag) => number::truthy(rt, flag)?,
        None => false,
    };
    check_not_in_handler(rt, this, "Parse")?;
    let data = args[0];
    if let Some(text) = Gc::<string::Str>::downcast(data) {
        let encoded = string::encode(rt, text, Value::MISSING, Value::MISSING)?;
        state(rt, &this)?.core.borrow_mut().force_encoding("utf-8");
        return parse(rt, this, &encoded, fin);
    }
    let data = buffer::to_vec(rt, data)?;
    parse(rt, this, &data, fin)
}

fn parse_file(rt: &mut Rt, this: Value, file: Value) -> PyResult<Value> {
    check_not_in_handler(rt, this, "ParseFile")?;
    let key = intern::intern_static(rt, "read")?;
    let Some(read) = attribute::getattr_opt(rt, file, key)? else {
        return Err(rt.raise(Exc::TypeError, "argument must have 'read' attribute"));
    };
    loop {
        let size = int::from_i64(rt, READ_SIZE)?;
        let chunk = call::call(rt, read, &[size], Value::NONE)?;
        let Some(data) = Gc::<bytes::Bytes>::downcast(chunk) else {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "read() did not return a bytes object (type={})",
                    rt.type_name(chunk)
                ),
            ));
        };
        let data = bytes::as_bytes(&data).to_vec();
        let fin = data.is_empty();
        parse(rt, this, &data, fin)?;
        if fin {
            return Ok(small(1));
        }
    }
}

fn set_base(rt: &mut Rt, this: Value, base: Value) -> PyResult<Value> {
    state(rt, &this)?;
    if Gc::<string::Str>::downcast(base).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!("SetBase() argument must be str, not {}", rt.type_name(base)),
        ));
    }
    set_field(rt, this, FIELD_BASE, base);
    Ok(Value::NONE)
}

fn get_base(rt: &mut Rt, this: Value) -> PyResult<Value> {
    state(rt, &this)?;
    Ok(field(rt, this, FIELD_BASE))
}

fn input_context(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let parser = state(rt, &this)?;
    let Some(at) = parser.current.get() else {
        return Ok(Value::NONE);
    };
    let data = parser.core.borrow().input_context(at);
    bytes::from_bytes(rt, &data)
}

fn external_parser(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let parser = state(rt, &this)?;
    let context = args[0];
    let context = if context.is_none() {
        None
    } else if let Some(text) = Gc::<string::Str>::downcast(context) {
        Some(text.to_string())
    } else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "ExternalEntityParserCreate() argument 1 must be str or None, not {}",
                rt.type_name(context)
            ),
        ));
    };
    let encoding = match args.get(1) {
        Some(&value) => match Gc::<string::Str>::downcast(value) {
            Some(text) => Some(text.to_string()),
            None => {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "ExternalEntityParserCreate() argument 2 must be str, not {}",
                        rt.type_name(value)
                    ),
                ));
            }
        },
        None => None,
    };
    let dtd = parser.core.borrow().dtd.clone();
    let param_parsing = parser.core.borrow().param_parsing;
    let mode = if context.is_some() {
        Mode::ExternalEntity
    } else {
        Mode::ExternalSubset
    };
    let intern = field(rt, this, FIELD_INTERN);
    let child = create(rt, encoding, parser.separator.clone(), intern, dtd, mode)?;
    let new = native::get::<Parser>(&child).expect("parser payload");
    {
        let mut core = new.core.borrow_mut();
        core.param_parsing = param_parsing;
        if let Some(context) = &context {
            core.set_context(context);
        }
    }
    new.ordered.set(parser.ordered.get());
    new.specified.set(parser.specified.get());
    // libexpat's `XML_ExternalEntityParserCreate` copies the parent's reparse deferral.
    new.reparse.set(parser.reparse.get());
    new.prefixes.set(parser.prefixes.get());
    new.buffer_size.set(parser.buffer_size.get());
    if parser.buffer.borrow().is_some() {
        *new.buffer.borrow_mut() = Some(String::new());
    }
    for index in 0..HANDLERS {
        let value = field(rt, this, index);
        set_field(rt, child, index, value);
    }
    let base = field(rt, this, FIELD_BASE);
    set_field(rt, child, FIELD_BASE, base);
    Ok(child)
}

fn set_param_entity_parsing(rt: &mut Rt, this: Value, flag: Value) -> PyResult<Value> {
    let parser = state(rt, &this)?;
    let flag = super::super::socket::c_int(rt, flag)?;
    let mut core = parser.core.borrow_mut();
    if core.started {
        return Ok(small(0));
    }
    core.param_parsing = flag;
    Ok(small(1))
}

fn use_foreign_dtd(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let parser = state(rt, &this)?;
    let flag = match args.first() {
        Some(&flag) => number::truthy(rt, flag)?,
        None => true,
    };
    if parser.core.borrow().started {
        let at = parser.core.borrow().processed();
        let (line, column, _) = parser.core.borrow_mut().locate(at);
        return Err(expat_error(
            rt,
            code::CANT_CHANGE_FEATURE_ONCE_PARSING,
            line,
            column,
        ));
    }
    parser.core.borrow_mut().foreign_dtd = flag;
    Ok(Value::NONE)
}

fn get_reparse(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(state(rt, &this)?.reparse.get()))
}

fn set_reparse(rt: &mut Rt, this: Value, flag: Value) -> PyResult<Value> {
    let parser = state(rt, &this)?;
    let flag = number::truthy(rt, flag)?;
    parser.reparse.set(flag);
    Ok(Value::NONE)
}

fn threshold(rt: &mut Rt, value: Value) -> PyResult<u64> {
    super::super::socket::unsigned(rt, value, u64::MAX >> 1, "unsigned long long")
}

fn amplification(rt: &mut Rt, value: Value) -> PyResult<f32> {
    let factor = objects::float::value(rt, value).map_or_else(
        || {
            let integer = number::index(rt, value)?;
            Ok(int::to_i64(integer).unwrap_or(i64::MAX) as f64)
        },
        Ok,
    )?;
    if factor.is_nan() || factor < 1.0 {
        return Err(raise_error(
            rt,
            "'max_factor' must be at least 1.0",
            code::INVALID_ARGUMENT,
            None,
        ));
    }
    Ok(factor as f32)
}

/// libexpat's amplification setters fail for a child parser: `ExpatError: parser must be a
/// root parser` (`set_invalid_arg`), after the argument was converted and checked.
fn require_root(rt: &mut Rt, parser: &Parser) -> PyResult<()> {
    if parser.core.borrow().is_root() {
        return Ok(());
    }
    Err(raise_error(
        rt,
        "parser must be a root parser",
        code::INVALID_ARGUMENT,
        None,
    ))
}

fn set_bl_threshold(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let parser = state(rt, &this)?;
    let threshold = threshold(rt, value)?;
    require_root(rt, parser)?;
    parser.core.borrow_mut().threshold = threshold;
    Ok(Value::NONE)
}

fn set_bl_amplification(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let parser = state(rt, &this)?;
    let factor = amplification(rt, value)?;
    require_root(rt, parser)?;
    parser.core.borrow_mut().amplification = factor;
    Ok(Value::NONE)
}

fn set_alloc_threshold(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let parser = state(rt, &this)?;
    let threshold = threshold(rt, value)?;
    require_root(rt, parser)?;
    parser.core.borrow_mut().alloc_threshold = threshold;
    Ok(Value::NONE)
}

fn set_alloc_amplification(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let parser = state(rt, &this)?;
    let factor = amplification(rt, value)?;
    require_root(rt, parser)?;
    parser.core.borrow_mut().alloc_amplification = factor;
    Ok(Value::NONE)
}

macro_rules! handler_slot {
    ($get:ident, $set:ident, $which:expr) => {
        fn $get(rt: &mut Rt, this: Value) -> PyResult<Value> {
            state(rt, &this)?;
            Ok(field(rt, this, $which as usize))
        }
        fn $set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
            set_handler(rt, this, $which, value)
        }
    };
}

fn set_handler(rt: &mut Rt, this: Value, which: Handler, value: Option<Value>) -> PyResult<()> {
    state(rt, &this)?;
    let Some(value) = value else {
        return Err(rt.raise(Exc::RuntimeError, "Cannot delete attribute"));
    };
    if which == Handler::CharacterData {
        flush(rt, this)?;
    }
    set_field(rt, this, which as usize, value);
    Ok(())
}

handler_slot!(get_start_element, set_start_element, Handler::StartElement);
handler_slot!(get_end_element, set_end_element, Handler::EndElement);
handler_slot!(get_pi, set_pi, Handler::ProcessingInstruction);
handler_slot!(
    get_character_data,
    set_character_data,
    Handler::CharacterData
);
handler_slot!(get_unparsed, set_unparsed, Handler::UnparsedEntityDecl);
handler_slot!(get_notation, set_notation, Handler::NotationDecl);
handler_slot!(get_start_ns, set_start_ns, Handler::StartNamespaceDecl);
handler_slot!(get_end_ns, set_end_ns, Handler::EndNamespaceDecl);
handler_slot!(get_comment, set_comment, Handler::Comment);
handler_slot!(get_start_cdata, set_start_cdata, Handler::StartCdataSection);
handler_slot!(get_end_cdata, set_end_cdata, Handler::EndCdataSection);
handler_slot!(get_default, set_default, Handler::Default);
handler_slot!(
    get_default_expand,
    set_default_expand,
    Handler::DefaultExpand
);
handler_slot!(
    get_not_standalone,
    set_not_standalone,
    Handler::NotStandalone
);
handler_slot!(
    get_external_ref,
    set_external_ref,
    Handler::ExternalEntityRef
);
handler_slot!(
    get_start_doctype,
    set_start_doctype,
    Handler::StartDoctypeDecl
);
handler_slot!(get_end_doctype, set_end_doctype, Handler::EndDoctypeDecl);
handler_slot!(get_entity_decl, set_entity_decl, Handler::EntityDecl);
handler_slot!(get_xml_decl, set_xml_decl, Handler::XmlDecl);
handler_slot!(get_element_decl, set_element_decl, Handler::ElementDecl);
handler_slot!(get_attlist_decl, set_attlist_decl, Handler::AttlistDecl);
handler_slot!(get_skipped, set_skipped, Handler::SkippedEntity);

fn truthy_setting(rt: &mut Rt, value: Option<Value>) -> PyResult<bool> {
    match value {
        Some(value) => number::truthy(rt, value),
        None => Err(rt.raise(Exc::RuntimeError, "Cannot delete attribute")),
    }
}

fn get_buffer_text(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(
        state(rt, &this)?.buffer.borrow().is_some(),
    ))
}

fn set_buffer_text(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let parser = state(rt, &this)?;
    let flag = truthy_setting(rt, value)?;
    if flag {
        let mut buffer = parser.buffer.borrow_mut();
        if buffer.is_none() {
            *buffer = Some(String::new());
            parser.buffer_used.set(0);
        }
    } else {
        flush(rt, this)?;
        *parser.buffer.borrow_mut() = None;
    }
    Ok(())
}

fn get_buffer_size(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let size = state(rt, &this)?.buffer_size.get();
    int::from_i64(rt, size as i64)
}

fn set_buffer_size(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let parser = state(rt, &this)?;
    let Some(value) = value else {
        return Err(rt.raise(Exc::RuntimeError, "Cannot delete attribute"));
    };
    if !value.is_int_or_bool() && !rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        return Err(rt.raise(Exc::TypeError, "buffer_size must be an integer"));
    }
    let size = int::to_i64(number::index(rt, value)?).unwrap_or(i64::MAX);
    if size <= 0 {
        return Err(rt.raise(Exc::ValueError, "buffer_size must be greater than zero"));
    }
    if size > i64::from(i32::MAX) {
        return Err(rt.raise(
            Exc::ValueError,
            format!("buffer_size must not be greater than {}", i32::MAX),
        ));
    }
    if parser.buffer.borrow().is_some() {
        flush(rt, this)?;
    }
    parser.buffer_size.set(size as usize);
    Ok(())
}

fn get_buffer_used(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let used = state(rt, &this)?.buffer_used.get();
    int::from_i64(rt, used as i64)
}

macro_rules! flag_slot {
    ($get:ident, $set:ident, $field:ident) => {
        fn $get(rt: &mut Rt, this: Value) -> PyResult<Value> {
            Ok(Value::from_bool(state(rt, &this)?.$field.get()))
        }
        fn $set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
            let parser = state(rt, &this)?;
            let flag = truthy_setting(rt, value)?;
            parser.$field.set(flag);
            Ok(())
        }
    };
}

flag_slot!(get_ordered, set_ordered, ordered);
flag_slot!(get_specified, set_specified, specified);
flag_slot!(get_prefixes, set_prefixes, prefixes);

fn get_intern(rt: &mut Rt, this: Value) -> PyResult<Value> {
    state(rt, &this)?;
    Ok(field(rt, this, FIELD_INTERN))
}

/// `(line, column, byte)` of the current event, or of the processed input's end.
fn current(rt: &mut Rt, this: Value) -> PyResult<(u64, u64, i64)> {
    let parser = state(rt, &this)?;
    if let Some((_, line, column, byte)) = parser.error.get() {
        return Ok((line, column, byte));
    }
    let mut core = parser.core.borrow_mut();
    if !core.started {
        return Ok((1, 0, -1));
    }
    let at = parser.current.get().unwrap_or_else(|| core.processed());
    Ok(core.locate(at))
}

fn error_position(rt: &mut Rt, this: Value) -> PyResult<(u8, u64, u64, i64)> {
    Ok(state(rt, &this)?.error.get().unwrap_or((0, 1, 0, -1)))
}

fn current_line(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (line, _, _) = current(rt, this)?;
    int::from_i64(rt, line as i64)
}

fn current_column(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (_, column, _) = current(rt, this)?;
    int::from_i64(rt, column as i64)
}

fn current_byte(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (_, _, byte) = current(rt, this)?;
    int::from_i64(rt, byte)
}

fn error_code(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let parser = state(rt, &this)?;
    if parser.aborted.get() {
        return Ok(small(i64::from(code::ABORTED)));
    }
    let (code, _, _, _) = error_position(rt, this)?;
    Ok(small(i64::from(code)))
}

// libexpat's `XML_GetErrorLineNumber`, `XML_GetErrorColumnNumber` and `XML_GetErrorByteIndex`
// are its `XML_GetCurrent*` functions: inside a handler they give the current position.
fn error_line(rt: &mut Rt, this: Value) -> PyResult<Value> {
    current_line(rt, this)
}

fn error_column(rt: &mut Rt, this: Value) -> PyResult<Value> {
    current_column(rt, this)
}

fn error_byte(rt: &mut Rt, this: Value) -> PyResult<Value> {
    current_byte(rt, this)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("Parse", NativeFn::Positional { min: 1, max: 2, f: parse_method }).with_doc(
        "Parse($self, data, isfinal=False, /)\n--\n\nParse XML data.\n\n`isfinal\' should be true at end of input.",
    ),
    MethodDef::method("ParseFile", NativeFn::OneArg(parse_file))
        .with_doc("ParseFile($self, file, /)\n--\n\nParse XML data from file-like object."),
    MethodDef::method("SetBase", NativeFn::OneArg(set_base))
        .with_doc("SetBase($self, base, /)\n--\n\nSet the base URL for the parser."),
    MethodDef::method("GetBase", NativeFn::NoArgs(get_base))
        .with_doc("GetBase($self, /)\n--\n\nReturn base URL string for the parser."),
    MethodDef::method("GetInputContext", NativeFn::NoArgs(input_context)).with_doc(
        "GetInputContext($self, /)\n--\n\nReturn the untranslated text of the input that caused the current event.\n\nIf the event was generated by a large amount of text (such as a start tag\nfor an element with many attributes), not all of the text may be available.",
    ),
    MethodDef::method(
        "ExternalEntityParserCreate",
        NativeFn::Positional { min: 1, max: 2, f: external_parser },
    )
    .with_doc(
        "ExternalEntityParserCreate($self, context, encoding=<unrepresentable>,\n                           /)\n--\n\nCreate a parser for parsing an external entity based on the information passed to the ExternalEntityRefHandler.",
    ),
    MethodDef::method("SetParamEntityParsing", NativeFn::OneArg(set_param_entity_parsing)).with_doc(
        "SetParamEntityParsing($self, flag, /)\n--\n\nControls parsing of parameter entities (including the external DTD subset).\n\nPossible flag values are XML_PARAM_ENTITY_PARSING_NEVER,\nXML_PARAM_ENTITY_PARSING_UNLESS_STANDALONE and\nXML_PARAM_ENTITY_PARSING_ALWAYS. Returns true if setting the flag\nwas successful.",
    ),
    MethodDef::method("UseForeignDTD", NativeFn::Positional { min: 0, max: 1, f: use_foreign_dtd })
        .with_doc(
            "UseForeignDTD($self, flag=True, /)\n--\n\nAllows the application to provide an artificial external subset if one is not specified as part of the document instance.\n\nThis readily allows the use of a \'default\' document type controlled by the\napplication, while still getting the advantage of providing document type\ninformation to the parser. \'flag\' defaults to True if not provided.",
        ),
    MethodDef::method("GetReparseDeferralEnabled", NativeFn::NoArgs(get_reparse))
        .with_doc("GetReparseDeferralEnabled($self, /)\n--\n\nRetrieve reparse deferral enabled status; always returns false with Expat <2.6.0."),
    MethodDef::method("SetReparseDeferralEnabled", NativeFn::OneArg(set_reparse))
        .with_doc("SetReparseDeferralEnabled($self, enabled, /)\n--\n\nEnable/Disable reparse deferral; enabled by default with Expat >=2.6.0."),
    MethodDef::method(
        "SetBillionLaughsAttackProtectionActivationThreshold",
        NativeFn::OneArg(set_bl_threshold),
    ),
    MethodDef::method(
        "SetBillionLaughsAttackProtectionMaximumAmplification",
        NativeFn::OneArg(set_bl_amplification),
    ),
    MethodDef::method("SetAllocTrackerActivationThreshold", NativeFn::OneArg(set_alloc_threshold)),
    MethodDef::method(
        "SetAllocTrackerMaximumAmplification",
        NativeFn::OneArg(set_alloc_amplification),
    ),
    MethodDef::getset("StartElementHandler", get_start_element, set_start_element),
    MethodDef::getset("EndElementHandler", get_end_element, set_end_element),
    MethodDef::getset("ProcessingInstructionHandler", get_pi, set_pi),
    MethodDef::getset("CharacterDataHandler", get_character_data, set_character_data),
    MethodDef::getset("UnparsedEntityDeclHandler", get_unparsed, set_unparsed),
    MethodDef::getset("NotationDeclHandler", get_notation, set_notation),
    MethodDef::getset("StartNamespaceDeclHandler", get_start_ns, set_start_ns),
    MethodDef::getset("EndNamespaceDeclHandler", get_end_ns, set_end_ns),
    MethodDef::getset("CommentHandler", get_comment, set_comment),
    MethodDef::getset("StartCdataSectionHandler", get_start_cdata, set_start_cdata),
    MethodDef::getset("EndCdataSectionHandler", get_end_cdata, set_end_cdata),
    MethodDef::getset("DefaultHandler", get_default, set_default),
    MethodDef::getset("DefaultHandlerExpand", get_default_expand, set_default_expand),
    MethodDef::getset("NotStandaloneHandler", get_not_standalone, set_not_standalone),
    MethodDef::getset("ExternalEntityRefHandler", get_external_ref, set_external_ref),
    MethodDef::getset("StartDoctypeDeclHandler", get_start_doctype, set_start_doctype),
    MethodDef::getset("EndDoctypeDeclHandler", get_end_doctype, set_end_doctype),
    MethodDef::getset("EntityDeclHandler", get_entity_decl, set_entity_decl),
    MethodDef::getset("XmlDeclHandler", get_xml_decl, set_xml_decl),
    MethodDef::getset("ElementDeclHandler", get_element_decl, set_element_decl),
    MethodDef::getset("AttlistDeclHandler", get_attlist_decl, set_attlist_decl),
    MethodDef::getset("SkippedEntityHandler", get_skipped, set_skipped),
    MethodDef::getset("buffer_text", get_buffer_text, set_buffer_text),
    MethodDef::getset("buffer_size", get_buffer_size, set_buffer_size),
    MethodDef::getter("buffer_used", get_buffer_used),
    MethodDef::getset("ordered_attributes", get_ordered, set_ordered),
    MethodDef::getset("specified_attributes", get_specified, set_specified),
    MethodDef::getset("namespace_prefixes", get_prefixes, set_prefixes),
    MethodDef::getter("intern", get_intern),
    MethodDef::getter("ErrorCode", error_code),
    MethodDef::getter("ErrorLineNumber", error_line),
    MethodDef::getter("ErrorColumnNumber", error_column),
    MethodDef::getter("ErrorByteIndex", error_byte),
    MethodDef::getter("CurrentLineNumber", current_line),
    MethodDef::getter("CurrentColumnNumber", current_column),
    MethodDef::getter("CurrentByteIndex", current_byte),
];
