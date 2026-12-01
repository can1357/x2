//! Native I/O base classes and their protocol-based default implementations.

use super::*;
use objects::{ErrArg, TypeFlags, buffer, bytes, container, list, native, typeops};

/// Registry identity of `_io._IOBase`.
pub static IO_BASE: TypeKey = TypeKey::new("_io._IOBase");
/// Registry identity of `_io._RawIOBase`.
pub static RAW_IO_BASE: TypeKey = TypeKey::new("_io._RawIOBase");
/// Registry identity of `_io._BufferedIOBase`.
pub static BUFFERED_IO_BASE: TypeKey = TypeKey::new("_io._BufferedIOBase");
/// Registry identity of `_io._TextIOBase`.
pub static TEXT_IO_BASE: TypeKey = TypeKey::new("_io._TextIOBase");
/// Registry identity of the OSError/ValueError subclass `io.UnsupportedOperation`.
pub static UNSUPPORTED_OPERATION: TypeKey = TypeKey::new("io.UnsupportedOperation");

struct Base;
// SAFETY: the payload contains no GC edges or owned native resources.
unsafe impl native::NativeObject for Base {}

/// Whether `object` is an instance of a Python subclass of the I/O base classes, with no
/// native stream state of its own.
pub(super) fn is_plain(object: Value) -> bool {
    native::get::<Base>(&object).is_some()
}

/// Creates the four subclassable base classes and the shared exception type.
pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    if vm.registered_type(&UNSUPPORTED_OPERATION).is_none() {
        let os_error = vm.rt.ty(BuiltinType::OSError);
        let value_error = vm.rt.ty(BuiltinType::ValueError);
        let class = typeops::new_static_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name: "UnsupportedOperation",
                module: "io",
                doc: Some("Unsupported operation."),
                layout: os_error.layout(),
                flags: TypeFlags::BASE_TYPE,
                methods: &[],
            },
            &[os_error, value_error],
        )?;
        vm.register_type(&UNSUPPORTED_OPERATION, class);
    }
    for (key, name, base, methods, doc) in [
        (
            &IO_BASE,
            "_IOBase",
            None,
            BASE_METHODS,
            "The abstract base class for all I/O classes, acting on streams of bytes.",
        ),
        (
            &RAW_IO_BASE,
            "_RawIOBase",
            Some(&IO_BASE),
            RAW_METHODS,
            "Base class for raw binary I/O.",
        ),
        (
            &BUFFERED_IO_BASE,
            "_BufferedIOBase",
            Some(&IO_BASE),
            BUFFERED_METHODS,
            "Base class for buffered IO objects.",
        ),
        (
            &TEXT_IO_BASE,
            "_TextIOBase",
            Some(&IO_BASE),
            TEXT_METHODS,
            "Base class for text I/O.",
        ),
    ] {
        if vm.registered_type(key).is_some() {
            continue;
        }
        let base = match base {
            Some(key) => vm.registered_type(key).expect("I/O base installed"),
            None => vm.rt.ty(BuiltinType::Object),
        };
        let class = typeops::new_static_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name,
                module: "_io",
                doc: Some(doc),
                layout: layout(),
                flags: TypeFlags::BASE_TYPE.union(TypeFlags::SUPPORTS_WEAKREF),
                methods,
            },
            &[base],
        )?;
        if core::ptr::eq(key, &IO_BASE) {
            typeops::set_native_allocator(&mut vm.rt, class, &BASE_ALLOCATOR)?;
        }
        vm.register_type(key, class);
    }
    Ok(())
}

fn new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("__new__ class");
    if !class.has_flags(TypeFlags::HEAP_TYPE)
        && (!args.is_empty()
            || Gc::<tuple::Tuple>::downcast(names).is_some_and(|t| tuple::len(t) != 0))
    {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{}() takes no arguments", class.display_name()),
        ));
    }
    let value = native::alloc(rt, class, Base)?;
    mark_open(rt, value);
    Ok(value)
}

fn report_finalizer_error(rt: &mut Rt, this: Value) {
    let exception = rt.take_exception();
    let message = if let Ok(rendered) = objects::repr::repr(rt, this) {
        let rendered = Gc::<string::Str>::downcast(rendered).expect("repr string");
        format!("Exception ignored while finalizing file {}", *rendered)
    } else {
        rt.clear_exception();
        "Exception ignored while finalizing file".to_owned()
    };
    rt.report_unraisable(exception, Value::NONE, &message);
}

fn finalizer_warning(rt: &mut Rt, this: Value) -> PyResult<()> {
    let key = intern::intern_static(rt, "_dealloc_warn")?;
    let method = if let Some(method) = attribute::getattr_opt(rt, this, key)? {
        Some(method)
    } else {
        let key = intern::intern_static(rt, "buffer")?;
        match attribute::getattr_opt(rt, this, key)? {
            Some(buffer) if !buffer.is_none() => {
                let key = intern::intern_static(rt, "_dealloc_warn")?;
                attribute::getattr_opt(rt, buffer, key)?
            }
            _ => None,
        }
    };
    if let Some(method) = method {
        call::call(rt, method, &[this], Value::NONE)?;
    }
    Ok(())
}

/// Finalizes one I/O layer; normal close cascades to its owned inner layers.
pub(super) fn finalize(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if super::is_standard_stream(this) || super::is_shutdown_stream(rt, this) {
        return Ok(Value::NONE);
    }
    let Ok(closed) = getattr(rt, this, "closed").and_then(|value| number::truthy(rt, value)) else {
        // Half-initialized and detached objects have no resource to finalize.
        rt.clear_exception();
        return Ok(Value::NONE);
    };
    if closed {
        return Ok(Value::NONE);
    }
    if !super::prepare_finalizer(this) {
        // IOBase's Python subclasses and memory streams have an ordinary dict flag.
        if setattr(rt, this, "_finalizing", Value::TRUE).is_err() {
            rt.clear_exception();
        }
    }
    if finalizer_warning(rt, this).is_err() {
        report_finalizer_error(rt, this);
    }
    if call_method(rt, this, "close", &[]).is_err() {
        report_finalizer_error(rt, this);
    }
    Ok(Value::NONE)
}

fn base_closed(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(
        rt.fields(this).expect("I/O fields").get(1) == Value::TRUE,
    ))
}

fn flush(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if base_closed(rt, this)? == Value::TRUE {
        return Err(closed_error(rt));
    }
    Ok(Value::NONE)
}

fn close(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if base_closed(rt, this)? == Value::TRUE {
        return Ok(Value::NONE);
    }
    let result = call_method(rt, this, "flush", &[]);
    mark_closed(rt, this);
    if result.is_ok() && !super::finalized(this) {
        let name = super::closed_name(rt)?;
        if super::base_closed_for_good(rt, this, name) {
            super::withdraw_finalizer(rt, this);
        }
    }
    result.map(|_| Value::NONE)
}

const fn false_capability(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(Value::FALSE)
}

fn fileno(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Err(unsupported(rt, "fileno"))
}

fn isatty(rt: &mut Rt, this: Value) -> PyResult<Value> {
    check_closed(rt, this)?;
    Ok(Value::FALSE)
}

fn seek(rt: &mut Rt, _this: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    Err(unsupported(rt, "seek"))
}

fn truncate(rt: &mut Rt, _this: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    Err(unsupported(rt, "truncate"))
}

fn tell(rt: &mut Rt, this: Value) -> PyResult<Value> {
    call_method(
        rt,
        this,
        "seek",
        &[
            Value::int(0).expect("zero"),
            Value::int(1).expect("relative"),
        ],
    )
}

fn check_closed_method(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let value = getattr(rt, this, "closed")?;
    if number::truthy(rt, value)? {
        return Err(if let Some(&message) = args.first() {
            if message.is_none() {
                closed_error(rt)
            } else {
                rt.raise(Exc::ValueError, message)
            }
        } else {
            closed_error(rt)
        });
    }
    Ok(Value::NONE)
}

fn capability(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    name: &'static str,
    message: &'static str,
) -> PyResult<Value> {
    let value = call_method(rt, this, name, &[])?;
    if !number::truthy(rt, value)? {
        let class = ty(rt, &UNSUPPORTED_OPERATION);
        let message = match args.first().copied().filter(|value| !value.is_none()) {
            Some(value) => value,
            None => string::from_str(rt, message)?,
        };
        return Err(rt.raise_class(class, message));
    }
    Ok(Value::NONE)
}

fn check_readable(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    capability(
        rt,
        this,
        args,
        "readable",
        "File or stream is not readable.",
    )
}

fn check_writable(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    capability(
        rt,
        this,
        args,
        "writable",
        "File or stream is not writable.",
    )
}

fn check_seekable(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    capability(
        rt,
        this,
        args,
        "seekable",
        "File or stream is not seekable.",
    )
}

fn enter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    check_closed(rt, this)?;
    Ok(this)
}

fn exit(rt: &mut Rt, this: Value, _args: &[Value]) -> PyResult<Value> {
    call_method(rt, this, "close", &[])
}

fn iterator(rt: &mut Rt, this: Value) -> PyResult<Value> {
    check_closed(rt, this)?;
    Ok(this)
}

fn next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let line = call_method(rt, this, "readline", &[])?;
    if container::len(rt, line)? == 0 {
        Err(rt.raise(Exc::StopIteration, ErrArg::Empty))
    } else {
        Ok(line)
    }
}

fn readline(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let limit = size(rt, args.first().copied().unwrap_or(Value::MISSING))?;
    let read = getattr(rt, this, "read")?;
    // Like CPython, a stream with `peek` reads up to the next newline in one call.
    let peek_name = intern::intern_static(rt, "peek")?;
    let peek = attribute::getattr_opt(rt, this, peek_name)?;
    let one = Value::int(1).expect("one");
    let mut output = Vec::new();
    while limit < 0 || output.len() < limit as usize {
        let mut readahead = 1;
        if let Some(peek) = peek {
            let ahead = call::call(rt, peek, &[one], Value::NONE)?;
            let Some(ahead) = Gc::<bytes::Bytes>::downcast(ahead) else {
                return Err(rt.raise(
                    Exc::OSError,
                    format!(
                        "peek() should have returned a bytes object, not '{}'",
                        rt.type_name(ahead)
                    ),
                ));
            };
            let ahead = bytes::as_bytes(&ahead);
            if !ahead.is_empty() {
                let ahead = &ahead[..if limit >= 0 {
                    ahead.len().min(limit as usize - output.len())
                } else {
                    ahead.len()
                }];
                readahead = memchr::memchr(b'\n', ahead).map_or(ahead.len(), |index| index + 1);
            }
        }
        let count = int::from_i64(rt, readahead as i64)?;
        let piece = call::call(rt, read, &[count], Value::NONE)?;
        let Some(piece) = Gc::<bytes::Bytes>::downcast(piece) else {
            return Err(rt.raise(
                Exc::OSError,
                format!(
                    "read() should have returned a bytes object, not '{}'",
                    rt.type_name(piece)
                ),
            ));
        };
        let piece = bytes::as_bytes(&piece);
        if piece.is_empty() {
            break;
        }
        output.extend_from_slice(piece);
        if output.last() == Some(&b'\n') {
            break;
        }
    }
    bytes::from_bytes(rt, &output)
}

fn readlines(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    check_closed(rt, this)?;
    let hint = size(rt, args.first().copied().unwrap_or(Value::MISSING))?;
    let result = list::from_slice(rt, &[])?;
    let values = Gc::<list::List>::exact(result).expect("list");
    let iterator = container::iter(rt, this)?;
    let mut total = 0usize;
    while let Some(line) = container::next(rt, iterator)? {
        list::append(rt, values, line)?;
        if hint > 0 {
            // CPython's `IOBase.readlines` stops once the total exceeds the hint (`BytesIO`
            // stops when it reaches it).
            total = total.saturating_add(container::len(rt, line)?);
            if total > hint as usize {
                break;
            }
        }
    }
    Ok(result)
}

fn writelines(rt: &mut Rt, this: Value, lines: Value) -> PyResult<Value> {
    check_closed(rt, this)?;
    let iterator = container::iter(rt, lines)?;
    while let Some(line) = container::next(rt, iterator)? {
        call_method(rt, this, "write", &[line])?;
    }
    Ok(Value::NONE)
}

/// `RawIOBase.read(size=-1)`; `from_frame` certifies a direct call from a bytecode call
/// window, so the final resize collects the views `readinto` dropped from the driver floor
/// up (`memoryview(b).cast('B')` in its returned frame, ADR 0120).
fn raw_read(rt: &mut Rt, this: Value, args: &[Value], from_frame: bool) -> PyResult<Value> {
    let count = size(rt, args.first().copied().unwrap_or(Value::MISSING))?;
    if count < 0 {
        return call_method(rt, this, "readall", &[]);
    }
    abi::rooted(rt, 1, |rt, slots| {
        slots.set(0, bytes::read_buffer(rt, count.unsigned_abs())?);
        let read = call_method(rt, this, "readinto", &[slots[0]])?;
        if read.is_none() {
            return Ok(Value::NONE);
        }
        let read = integer(rt, read)?;
        if read < 0 || read > count as i64 {
            return Err(rt.raise(
                Exc::ValueError,
                format!("readinto returned {read} outside buffer size {count}"),
            ));
        }
        // CPython resizes the buffer to what was read (a `BufferError` while `readinto` kept
        // an export of it, gh-60107), then takes its bytes.
        // SAFETY: the buffer is a registered root; past the conversion of the count this body
        // holds only its receiver and arguments. The certificate is the dispatch's.
        unsafe { bytes::take_read(rt, slots[0], read as usize, from_frame) }
    })
}

fn raw_readall(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let mut first = Value::NONE;
    let mut output = Vec::new();
    loop {
        let chunk = call_method(
            rt,
            this,
            "read",
            &[Value::int(DEFAULT_BUFFER_SIZE as i64).expect("buffer size")],
        )?;
        let current = Gc::<bytes::Bytes>::downcast(chunk);
        if !chunk.is_none() && current.is_none() {
            return Err(rt.raise(Exc::TypeError, "read() should return bytes"));
        }
        let data = current.as_ref().map_or(&[][..], bytes::as_bytes);
        if data.is_empty() {
            return if !output.is_empty() {
                bytes::from_bytes(rt, &output)
            } else if let Some(first) = Gc::<bytes::Bytes>::downcast(first) {
                let result = bytes::from_bytes(rt, bytes::as_bytes(&first));
                core::hint::black_box(first);
                result
            } else if chunk.is_none() {
                Ok(Value::NONE)
            } else {
                bytes::from_bytes(rt, &[])
            };
        }
        if let Some(saved) = Gc::<bytes::Bytes>::downcast(first) {
            output.extend_from_slice(bytes::as_bytes(&saved));
            first = Value::NONE;
        } else if output.is_empty() {
            first = chunk;
            continue;
        }
        output.extend_from_slice(data);
    }
}

fn not_implemented(rt: &mut Rt, _this: Value, _value: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::NotImplementedError, ErrArg::Empty))
}

fn unsupported_read(rt: &mut Rt, _this: Value, _args: &[Value]) -> PyResult<Value> {
    Err(unsupported(rt, "read"))
}

fn unsupported_readline(rt: &mut Rt, _this: Value, _args: &[Value]) -> PyResult<Value> {
    Err(unsupported(rt, "readline"))
}

fn unsupported_read1(rt: &mut Rt, _this: Value, _args: &[Value]) -> PyResult<Value> {
    Err(unsupported(rt, "read1"))
}

fn unsupported_write(rt: &mut Rt, _this: Value, _value: Value) -> PyResult<Value> {
    Err(unsupported(rt, "write"))
}

fn detach(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Err(unsupported(rt, "detach"))
}

fn buffered_readinto(
    rt: &mut Rt,
    this: Value,
    destination: Value,
    method: &'static str,
) -> PyResult<Value> {
    let destination =
        buffer::memoryview_with_flags(rt, destination, buffer::BufferFlags::WRITABLE)?;
    let length = buffer::get(rt, destination, buffer::BufferFlags::WRITABLE)?.nbytes();
    let count = int::from_i64(rt, length as i64)?;
    let source = call_method(rt, this, method, &[count])?;
    if source.is_none() {
        return Ok(Value::NONE);
    }
    let Some(source) = Gc::<bytes::Bytes>::downcast(source) else {
        return Err(rt.raise(Exc::TypeError, "read() should return bytes"));
    };
    let data = bytes::as_bytes(&source);
    if data.len() > length {
        return Err(rt.raise(Exc::ValueError, "read() returned too much data"));
    }
    {
        let mut view = buffer::get(rt, destination, buffer::BufferFlags::WRITABLE)?;
        view.as_mut_slice().expect("writable contiguous view")[..data.len()].copy_from_slice(data);
    }
    int::from_i64(rt, data.len() as i64)
}

fn readinto(rt: &mut Rt, this: Value, destination: Value) -> PyResult<Value> {
    buffered_readinto(rt, this, destination, "read")
}

fn readinto1(rt: &mut Rt, this: Value, destination: Value) -> PyResult<Value> {
    buffered_readinto(rt, this, destination, "read1")
}

fn text_write(rt: &mut Rt, _this: Value, value: Value) -> PyResult<Value> {
    if Gc::<string::Str>::downcast(value).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "write() argument 1 must be str, not {}",
                rt.type_name(value)
            ),
        ));
    }
    Err(unsupported(rt, "write"))
}

const fn none_attribute(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(Value::NONE)
}

/// `_IOBase`'s payload allocator: CPython's I/O base classes inherit `object.__new__`.
static BASE_ALLOCATOR: MethodDef = MethodDef::new(NativeFn::Keywords(new));

static BASE_METHODS: &[MethodDef] = &[
    MethodDef::method("__del__", NativeFn::NoArgs(finalize)),
    MethodDef::getset(
        "__dict__",
        objects::attrs::dict_get,
        objects::attrs::dict_set,
    ),
    MethodDef::method("close", NativeFn::NoArgs(close)),
    MethodDef::getter("closed", base_closed),
    MethodDef::method("flush", NativeFn::NoArgs(flush)),
    MethodDef::method("fileno", NativeFn::NoArgs(fileno)),
    MethodDef::method("isatty", NativeFn::NoArgs(isatty)),
    MethodDef::method("readable", NativeFn::NoArgs(false_capability)),
    MethodDef::method("writable", NativeFn::NoArgs(false_capability)),
    MethodDef::method("seekable", NativeFn::NoArgs(false_capability)),
    MethodDef::method("seek", NativeFn::Keywords(seek)),
    MethodDef::method("tell", NativeFn::NoArgs(tell)),
    MethodDef::method("truncate", NativeFn::Keywords(truncate)),
    MethodDef::method(
        "_checkClosed",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: check_closed_method,
        },
    ),
    MethodDef::method(
        "_checkReadable",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: check_readable,
        },
    ),
    MethodDef::method(
        "_checkWritable",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: check_writable,
        },
    ),
    MethodDef::method(
        "_checkSeekable",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: check_seekable,
        },
    ),
    MethodDef::method("__enter__", NativeFn::NoArgs(enter)),
    MethodDef::method(
        "__exit__",
        NativeFn::Positional {
            min: 3,
            max: 3,
            f: exit,
        },
    ),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator)),
    MethodDef::method("__next__", NativeFn::NoArgs(next)),
    MethodDef::method(
        "readline",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: readline,
        },
    ),
    MethodDef::method(
        "readlines",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: readlines,
        },
    ),
    MethodDef::method("writelines", NativeFn::OneArg(writelines)),
];
static RAW_METHODS: &[MethodDef] = &[
    MethodDef::method(
        "read",
        NativeFn::PositionalWithFrameOrigin {
            min: 0,
            max: 1,
            f: raw_read,
        },
    ),
    MethodDef::method("readall", NativeFn::NoArgs(raw_readall)),
    MethodDef::method("readinto", NativeFn::OneArg(not_implemented)),
    MethodDef::method("write", NativeFn::OneArg(not_implemented)),
];
static BUFFERED_METHODS: &[MethodDef] = &[
    MethodDef::method(
        "read",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: unsupported_read,
        },
    ),
    MethodDef::method(
        "read1",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: unsupported_read1,
        },
    ),
    MethodDef::method("readinto", NativeFn::OneArg(readinto)),
    MethodDef::method("readinto1", NativeFn::OneArg(readinto1)),
    MethodDef::method("write", NativeFn::OneArg(unsupported_write)),
    MethodDef::method("detach", NativeFn::NoArgs(detach)),
];
static TEXT_METHODS: &[MethodDef] = &[
    MethodDef::method(
        "read",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: unsupported_read,
        },
    ),
    MethodDef::method(
        "readline",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: unsupported_readline,
        },
    ),
    MethodDef::method("write", NativeFn::OneArg(text_write)),
    MethodDef::method("detach", NativeFn::NoArgs(detach)),
    MethodDef::getter("encoding", none_attribute),
    MethodDef::getter("errors", none_attribute),
    MethodDef::getter("newlines", none_attribute),
];
