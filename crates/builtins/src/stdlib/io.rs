//! Native binary and text I/O, sharing descriptor operations with `posix`.
//!
//! A replacement stream overriding `__del__` runs its own queued finalizer;
//! inherited I/O finalizers defer shutdown-protected streams until the final flush.

use abi::Value;
use objects::{
    BuiltinType, Exc, Gc, InstanceLayout, MethodDef, NativeFn, PyResult, Raised, Rt, Slot, Type,
    TypeFlags, attribute, call, int, intern, mro, native, number, slots, string, tuple,
};
use vm::{StateKey, TypeKey, VmThread};

macro_rules! io_noargs {
    ($payload:ty, $function:path) => {
        objects::NativeFn::NoArgs(|rt, this| {
            crate::stdlib::io::validate_payload::<$payload>(rt, this)?;
            let result = ($function)(rt, this);
            crate::stdlib::io::sync_payload::<$payload>(rt, this)?;
            result
        })
    };
}
/// `io_noargs!` passing the call's provenance (`NativeFn::NoArgsWithFrameOrigin`).
macro_rules! io_noargs_frame {
    ($payload:ty, $function:path) => {
        objects::NativeFn::NoArgsWithFrameOrigin(|rt, this, from_frame| {
            crate::stdlib::io::validate_payload::<$payload>(rt, this)?;
            let result = ($function)(rt, this, from_frame);
            crate::stdlib::io::sync_payload::<$payload>(rt, this)?;
            result
        })
    };
}
macro_rules! io_onearg {
    ($payload:ty, $function:path) => {
        objects::NativeFn::OneArg(|rt, this, value| {
            crate::stdlib::io::validate_payload::<$payload>(rt, this)?;
            let result = ($function)(rt, this, value);
            crate::stdlib::io::sync_payload::<$payload>(rt, this)?;
            result
        })
    };
}
macro_rules! io_keywords {
    ($payload:ty, $function:path) => {
        objects::NativeFn::Keywords(|rt, this, args, names| {
            crate::stdlib::io::validate_payload::<$payload>(rt, this)?;
            let result = ($function)(rt, this, args, names);
            crate::stdlib::io::sync_payload::<$payload>(rt, this)?;
            result
        })
    };
}
macro_rules! io_positional {
    ($payload:ty, $minimum:expr, $maximum:expr, $function:path) => {
        objects::NativeFn::Positional {
            min: $minimum,
            max: $maximum,
            f: |rt, this, args| {
                crate::stdlib::io::validate_payload::<$payload>(rt, this)?;
                let result = ($function)(rt, this, args);
                crate::stdlib::io::sync_payload::<$payload>(rt, this)?;
                result
            },
        }
    };
}
/// `io_positional!` passing the call's provenance (`NativeFn::PositionalWithFrameOrigin`).
macro_rules! io_positional_frame {
    ($payload:ty, $minimum:expr, $maximum:expr, $function:path) => {
        objects::NativeFn::PositionalWithFrameOrigin {
            min: $minimum,
            max: $maximum,
            f: |rt, this, args, from_frame| {
                crate::stdlib::io::validate_payload::<$payload>(rt, this)?;
                let result = ($function)(rt, this, args, from_frame);
                crate::stdlib::io::sync_payload::<$payload>(rt, this)?;
                result
            },
        }
    };
}
macro_rules! io_get {
    ($payload:ty, $function:path) => {
        |rt, this| {
            crate::stdlib::io::validate_payload::<$payload>(rt, this)?;
            let result = ($function)(rt, this);
            crate::stdlib::io::sync_payload::<$payload>(rt, this)?;
            result
        }
    };
}
macro_rules! io_set {
    ($payload:ty, $function:path) => {
        |rt, this, value| {
            crate::stdlib::io::validate_payload::<$payload>(rt, this)?;
            let result = ($function)(rt, this, value);
            crate::stdlib::io::sync_payload::<$payload>(rt, this)?;
            result
        }
    };
}

mod base;
mod buffered;
mod file;
mod memory;
mod open;
mod text;

pub use base::{BUFFERED_IO_BASE, IO_BASE, RAW_IO_BASE, TEXT_IO_BASE, UNSUPPORTED_OPERATION};
pub use buffered::{BUFFERED_RANDOM, BUFFERED_READER, BUFFERED_RW_PAIR, BUFFERED_WRITER};
pub(crate) use buffered::consume_read_ahead;
pub use file::FILE_IO;
pub use memory::{BYTES_IO, BYTES_IO_BUFFER, STRING_IO};
pub(crate) use memory::export_binary_buffer;
pub use open::OPEN_FUNCTION;
pub use text::{INCREMENTAL_NEWLINE_DECODER, TEXT_CODEC, TEXT_IO_WRAPPER};
pub(crate) use memory::{string_io_print, string_io_print_fits};
pub(crate) use text::{
    exact_pair_fits, exact_print_fits, exact_write, exact_write_pair, exact_write_plan,
    exact_write_print,
};
#[cfg(unix)]
pub(crate) use text::write_direct;

/// CPython 3.14's default binary buffer size, in bytes.
pub const DEFAULT_BUFFER_SIZE: usize = 131_072;
/// Original process streams, rooted independently of Python's mutable sys attributes.
pub static STANDARD_STREAMS: StateKey = StateKey::new("_io.standard_streams");
/// Records early registration of the final standard-stream flush.
pub static STDIO_FLUSH_REGISTERED: StateKey = StateKey::new("_io.flush_registered");
/// Startup/current stream roots and their ownership chains, held through shutdown flush.
pub static SHUTDOWN_STREAMS: StateKey = StateKey::new("_io.shutdown_streams");

/// Creates `_io` lazily, exposing the same classes used by the standard streams.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    install_stream_types(vm)?;
    memory::install(vm)?;
    mark_heap_types(vm, &[&BYTES_IO, &STRING_IO, &BYTES_IO_BUFFER]);
    let module = crate::module::new(vm, "_io")?;
    let doc = string::from_str(
        &mut vm.rt,
        "The io module provides the Python interfaces to stream handling.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for (name, key) in [
        ("_IOBase", &IO_BASE),
        ("_RawIOBase", &RAW_IO_BASE),
        ("_BufferedIOBase", &BUFFERED_IO_BASE),
        ("_TextIOBase", &TEXT_IO_BASE),
        ("FileIO", &FILE_IO),
        ("BytesIO", &BYTES_IO),
        ("StringIO", &STRING_IO),
        ("BufferedReader", &BUFFERED_READER),
        ("BufferedWriter", &BUFFERED_WRITER),
        ("BufferedRandom", &BUFFERED_RANDOM),
        ("BufferedRWPair", &BUFFERED_RW_PAIR),
        ("TextIOWrapper", &TEXT_IO_WRAPPER),
        ("IncrementalNewlineDecoder", &INCREMENTAL_NEWLINE_DECODER),
        ("UnsupportedOperation", &UNSUPPORTED_OPERATION),
    ] {
        let value = vm
            .registered_type(key)
            .expect("I/O type installed")
            .value(&vm.rt);
        crate::module::add(vm, module, name, value)?;
    }
    let blocking = vm.rt.ty(BuiltinType::BlockingIOError).value(&vm.rt);
    crate::module::add(vm, module, "BlockingIOError", blocking)?;
    let size = int::from_i64(&mut vm.rt, DEFAULT_BUFFER_SIZE as i64)?;
    crate::module::add(vm, module, "DEFAULT_BUFFER_SIZE", size)?;
    open::populate(vm, module)?;
    memory::populate(vm, module)?;
    Ok(module)
}

/// Installs the same open function object later exposed by `_io`.
pub(crate) fn install_builtins_open(vm: &mut VmThread, builtins: Value) -> PyResult<()> {
    open::install_builtin(vm, builtins)
}

/// Creates the `_io` stream classes once per interpreter (idempotent).
pub(crate) fn install_stream_types(vm: &mut VmThread) -> PyResult<()> {
    base::install(vm)?;
    file::install(vm)?;
    buffered::install(vm)?;
    text::install(vm)?;
    mark_heap_types(
        vm,
        &[
            &IO_BASE,
            &RAW_IO_BASE,
            &BUFFERED_IO_BASE,
            &TEXT_IO_BASE,
            &FILE_IO,
            &BUFFERED_READER,
            &BUFFERED_WRITER,
            &BUFFERED_RANDOM,
            &BUFFERED_RW_PAIR,
            &TEXT_IO_WRAPPER,
            &INCREMENTAL_NEWLINE_DECODER,
        ],
    );
    Ok(())
}

/// Marks native `_io` classes as heap types ([`Type::native_heap`]): CPython
/// creates every `_io` class with `PyType_FromSpec`.
fn mark_heap_types(vm: &VmThread, keys: &[&'static TypeKey]) {
    for &key in keys {
        if let Some(class) = vm.registered_type(key)
            && !class.has_flags(TypeFlags::HEAP_TYPE)
        {
            class.native_heap.set(true);
        }
    }
}

/// Installs the dedicated standard-stream flush, run after all shutdown finalizers.
pub(crate) fn register_stdio_flush(vm: &mut VmThread) {
    if vm.state(&STDIO_FLUSH_REGISTERED).is_unbound() {
        // Registered first so this snapshot runs after user atexit callbacks.
        vm.at_exit(protect_shutdown_streams);
        vm.set_flush_hook(Some(flush_standard_streams));
        vm.set_rooted_stdio_check(is_protected_stream);
        vm.set_state(&STDIO_FLUSH_REGISTERED, Value::TRUE);
    }
}

/// Installs real standard streams without eagerly creating or importing `_io`.
pub(crate) fn install_standard_streams(vm: &mut VmThread) -> PyResult<()> {
    if !vm.state(&STANDARD_STREAMS).is_unbound() {
        return Ok(());
    }
    register_stdio_flush(vm);
    install_stream_types(vm)?;
    let sys = crate::sys::module(vm)?;
    let vm::program::Flags {
        unbuffered,
        utf8_mode,
        ..
    } = vm::program::flags(vm);
    let configuration = std::env::var("PYTHONIOENCODING").ok();
    let (encoding, configured_errors): (&str, Option<&str>) = match configuration.as_deref() {
        None => ("utf-8", None),
        Some(value) => {
            let (encoding, errors) = value
                .split_once(':')
                .map_or((value, None), |(a, b)| (a, Some(b)));
            (
                if encoding.is_empty() {
                    "utf-8"
                } else {
                    encoding
                },
                errors
                    .filter(|errors| !errors.is_empty())
                    .or(if encoding.is_empty() {
                        None
                    } else {
                        Some("strict")
                    }),
            )
        }
    };
    let encoding = stdio_encoding(&mut vm.rt, encoding)?;
    let errors = string::from_str(
        &mut vm.rt,
        configured_errors.unwrap_or_else(|| default_stdio_errors(utf8_mode)),
    )?;
    let stderr_errors = intern::intern_static(&mut vm.rt, "backslashreplace")?;
    let mut streams = [Value::NONE; 3];
    for (descriptor, name, backup) in [
        (0, "stdin", "__stdin__"),
        (1, "stdout", "__stdout__"),
        (2, "stderr", "__stderr__"),
    ] {
        let stream = if super::posix::fd::is_valid(descriptor) {
            let mode = string::from_str(&mut vm.rt, if descriptor == 0 { "r" } else { "w" })?;
            let raw = construct(
                &mut vm.rt,
                &FILE_IO,
                &[
                    Value::int(i64::from(descriptor)).expect("standard fd"),
                    mode,
                    Value::FALSE,
                ],
            )?;
            mark_standard_stream(&mut vm.rt, raw)?;
            let label = string::from_str(
                &mut vm.rt,
                match descriptor {
                    0 => "<stdin>",
                    1 => "<stdout>",
                    _ => "<stderr>",
                },
            )?;
            setattr(&mut vm.rt, raw, "name", label)?;
            let terminal = super::posix::fd::isatty(descriptor);
            let binary = if descriptor != 0 && unbuffered {
                raw
            } else {
                let block_size = getattr(&mut vm.rt, raw, "_blksize")?;
                let size = integer(&mut vm.rt, block_size)?
                    .min(8 * 1024 * 1024)
                    .max(DEFAULT_BUFFER_SIZE as i64);
                let size = int::from_i64(&mut vm.rt, size)?;
                construct(
                    &mut vm.rt,
                    if descriptor == 0 {
                        &BUFFERED_READER
                    } else {
                        &BUFFERED_WRITER
                    },
                    &[raw, size],
                )?
            };
            mark_standard_stream(&mut vm.rt, binary)?;
            let errors = if descriptor == 2 {
                stderr_errors
            } else {
                errors
            };
            let line_buffering = !unbuffered && (descriptor == 2 || terminal);
            let stream = construct(
                &mut vm.rt,
                &TEXT_IO_WRAPPER,
                &[
                    binary,
                    encoding,
                    errors,
                    Value::NONE,
                    Value::from_bool(line_buffering),
                    Value::from_bool(unbuffered),
                ],
            )?;
            mark_standard_stream(&mut vm.rt, stream)?;
            setattr(&mut vm.rt, stream, "mode", mode)?;
            stream
        } else {
            Value::NONE
        };
        streams[descriptor as usize] = stream;
        crate::module::add(vm, sys, name, stream)?;
        crate::module::add(vm, sys, backup, stream)?;
    }
    let streams = tuple::from_slice(&mut vm.rt, &streams)?;
    vm.set_state(&STANDARD_STREAMS, streams);
    Ok(())
}

/// `config_get_stdio_errors`: `surrogateescape` in UTF-8 mode and in the C/POSIX locale and
/// its coercion targets, `strict` otherwise.
fn default_stdio_errors(utf8_mode: bool) -> &'static str {
    if utf8_mode {
        return "surrogateescape";
    }
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "C".to_owned());
    if matches!(
        locale.as_str(),
        "C" | "POSIX" | "C.UTF-8" | "C.utf8" | "UTF-8"
    ) {
        "surrogateescape"
    } else {
        "strict"
    }
}

fn stdio_encoding(rt: &mut Rt, encoding: &str) -> PyResult<Value> {
    if encoding.eq_ignore_ascii_case("utf-8") || encoding.eq_ignore_ascii_case("utf8") {
        return intern::intern_static(rt, "utf-8");
    }
    let requested = string::from_str(rt, encoding)?;
    let codecs = rt.import_module("codecs")?;
    let info = call_method(rt, codecs, "lookup", &[requested])?;
    getattr(rt, info, "name")
}

fn stream_roots(vm: &mut VmThread) -> [Value; 9] {
    let mut roots = [Value::NONE; 9];
    for (index, name) in [
        "stdin",
        "stdout",
        "stderr",
        "__stdin__",
        "__stdout__",
        "__stderr__",
    ]
    .into_iter()
    .enumerate()
    {
        match crate::sys::get(&mut vm.rt, name) {
            Ok(Some(stream)) => roots[index] = stream,
            Ok(None) => {}
            Err(_) => vm.rt.clear_exception(),
        }
    }
    if let Some(original) = Gc::<tuple::Tuple>::downcast(vm.state(&STANDARD_STREAMS)) {
        for index in 0..3 {
            roots[6 + index] = tuple::item(original, index);
        }
    }
    roots
}

fn contains_stream(streams: Gc<objects::list::List>, stream: Value) -> bool {
    (0..objects::list::len(streams))
        .any(|index| objects::list::item_at(streams, index) == Some(stream))
}

fn protect_shutdown_streams(vm: &mut VmThread) {
    let result = capture_shutdown_streams(vm);
    if result.is_err() {
        vm.rt.report_pending_unraisable(
            Value::NONE,
            "Exception ignored while preserving standard streams for finalization",
        );
    }
}

fn capture_shutdown_streams(vm: &mut VmThread) -> PyResult<()> {
    let roots = stream_roots(vm);
    let roots = tuple::from_slice(&mut vm.rt, &roots)?;
    let protected = objects::list::from_slice(&mut vm.rt, &[])?;
    let state = tuple::from_slice(&mut vm.rt, &[roots, protected])?;
    vm.set_state(&SHUTDOWN_STREAMS, state);
    let protected = Gc::<objects::list::List>::exact(protected).expect("shutdown stream list");
    let roots = Gc::<tuple::Tuple>::downcast(roots).expect("shutdown stream roots");
    for index in 0..tuple::len(roots) {
        let stream = tuple::item(roots, index);
        if !stream.is_none() && !contains_stream(protected, stream) {
            objects::list::append(&mut vm.rt, protected, stream)?;
        }
    }
    let mut index = 0;
    while index < objects::list::len(protected) {
        let stream = objects::list::item_at(protected, index).expect("shutdown stream index");
        let native_children = file::shutdown_children(stream)
            .or_else(|| buffered::shutdown_children(stream))
            .or_else(|| text::shutdown_children(stream));
        let children = if let Some(children) = native_children {
            children
        } else {
            let mut children = [Value::NONE; 2];
            for (slot, name) in ["buffer", "raw"].into_iter().enumerate() {
                let name = intern::intern_static(&mut vm.rt, name)?;
                match attribute::getattr_opt(&mut vm.rt, stream, name) {
                    Ok(Some(child)) => children[slot] = child,
                    Ok(None) => {}
                    Err(_) => vm.rt.clear_exception(),
                }
            }
            children
        };
        for child in children {
            if !child.is_none()
                && !child.is_unbound()
                && !child.is_missing()
                && !contains_stream(protected, child)
            {
                objects::list::append(&mut vm.rt, protected, child)?;
            }
        }
        index += 1;
    }
    Ok(())
}

/// Tests rooted shutdown stream identities without running Python or allocating.
pub(super) fn is_shutdown_stream(rt: &mut Rt, this: Value) -> bool {
    // SAFETY: native I/O entry points receive their current VmThread runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    vm.is_finalizing() && is_protected_stream(vm, this)
}

/// Whether the exit hooks protected `stream` (a `sys` stream, a canonical one, or a layer
/// under one) for the last stage of shutdown: rooted until then, so an exit collection
/// cannot finalize it, and its finalizer does nothing while shutdown runs. A worker's
/// relay streams are protected like canonical ones.
fn is_protected_stream(vm: &VmThread, stream: Value) -> bool {
    let Some(state) = Gc::<tuple::Tuple>::downcast(vm.state(&SHUTDOWN_STREAMS)) else {
        return false;
    };
    Gc::<objects::list::List>::downcast(tuple::item(state, 1))
        .is_some_and(|streams| contains_stream(streams, stream))
}

fn flush_standard_streams(vm: &mut VmThread) {
    let current = stream_roots(vm);
    let mut streams = [Value::NONE; 12];
    streams[0] = current[1];
    streams[1] = current[2];
    if let Some(state) = Gc::<tuple::Tuple>::downcast(vm.state(&SHUTDOWN_STREAMS)) {
        let roots =
            Gc::<tuple::Tuple>::downcast(tuple::item(state, 0)).expect("shutdown stream roots");
        for (slot, source) in [1, 2, 4, 5, 7, 8].into_iter().enumerate() {
            streams[2 + slot] = tuple::item(roots, source);
        }
    }
    streams[8] = current[4];
    streams[9] = current[5];
    streams[10] = current[7];
    streams[11] = current[8];
    for index in 0..streams.len() {
        let stream = streams[index];
        if stream.is_none() {
            continue;
        }
        if index < 10 && streams[10..].contains(&stream) {
            // Canonical streams run last, even when also present in sys attributes.
            continue;
        }
        if index < 10 && streams[..index].contains(&stream) || index == 11 && stream == streams[10]
        {
            continue;
        }
        let closed = (|| {
            let name = intern::intern_static(&mut vm.rt, "closed")?;
            match attribute::getattr_opt(&mut vm.rt, stream, name)? {
                Some(closed) => number::truthy(&mut vm.rt, closed),
                None => Ok(false),
            }
        })();
        match closed {
            Ok(true) => continue,
            Ok(false) => {}
            Err(_) => vm.rt.clear_exception(),
        }
        if call_method(&mut vm.rt, stream, "flush", &[]).is_err() {
            vm::traceback::write_unraisable(vm, stream);
        }
    }
    vm.set_state(&SHUTDOWN_STREAMS, Value::UNBOUND);
}

fn mark_standard_stream(rt: &mut Rt, this: Value) -> PyResult<()> {
    if file::mark_standard(this) || buffered::mark_standard(this) || text::mark_standard(this) {
        Ok(())
    } else {
        Err(rt.raise(Exc::TypeError, "invalid canonical standard stream payload"))
    }
}

/// Recognizes canonical stdio payloads whose shutdown lifetime is VM-managed.
pub(super) fn is_standard_stream(this: Value) -> bool {
    file::is_standard(this) || buffered::is_standard(this) || text::is_standard(this)
}

/// Sets the native finalizing flag without invoking subclass attribute setters.
pub(super) fn prepare_finalizer(this: Value) -> bool {
    file::prepare_finalizer(this)
        || buffered::prepare_finalizer(this)
        || text::prepare_finalizer(this)
}

/// Runs the common I/O finalizer for an owned inner layer.
pub(super) fn finalize_stream(rt: &mut Rt, this: Value) -> PyResult<Value> {
    base::finalize(rt, this)
}

/// `type(value)`'s name without its module (CPython's `_PyType_Name`), for messages.
pub(super) fn short_type_name(rt: &Rt, value: Value) -> String {
    let name = rt.type_name(value).to_string();
    match name.rsplit_once('.') {
        Some((_, short)) => short.to_owned(),
        None => name,
    }
}

pub(super) fn validate_payload<T: native::NativeObject>(rt: &mut Rt, this: Value) -> PyResult<()> {
    if native::get::<T>(&this).is_some() {
        Ok(())
    } else {
        Err(rt.raise(
            Exc::TypeError,
            format!("invalid native payload for '{}'", rt.type_name(this)),
        ))
    }
}

pub(super) fn sync_payload<T: native::NativeObject>(rt: &mut Rt, this: Value) -> PyResult<()> {
    if native::sync_external::<T>(rt, &this) {
        Ok(())
    } else {
        Err(rt.raise(
            Exc::TypeError,
            format!("invalid native payload for '{}'", rt.type_name(this)),
        ))
    }
}

pub(super) const fn layout() -> InstanceLayout {
    let mut layout = native::layout(2);
    layout.dict_field = 0;
    layout
}

pub(super) fn ty(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    // SAFETY: every native I/O entry point belongs to a VmThread.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(key)
        .expect("I/O type installed")
}

pub(super) fn construct(rt: &mut Rt, key: &'static TypeKey, args: &[Value]) -> PyResult<Value> {
    let class = ty(rt, key).value(rt);
    call::call(rt, class, args, Value::NONE)
}

pub(super) fn call_method(
    rt: &mut Rt,
    object: Value,
    name: &'static str,
    args: &[Value],
) -> PyResult<Value> {
    crate::io::call_method(rt, object, name, args)
}

pub(super) fn getattr(rt: &mut Rt, object: Value, name: &'static str) -> PyResult<Value> {
    let name = intern::intern_static(rt, name)?;
    attribute::getattr(rt, object, name)
}

pub(super) fn setattr(
    rt: &mut Rt,
    object: Value,
    name: &'static str,
    value: Value,
) -> PyResult<()> {
    let name = intern::intern_static(rt, name)?;
    attribute::setattr(rt, object, name, value)
}

pub(super) const fn default(value: Value, otherwise: Value) -> Value {
    if value.is_missing() { otherwise } else { value }
}

pub(super) fn integer(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let value = number::index(rt, value)?;
    int::to_i64(value).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        )
    })
}

pub(super) fn size(rt: &mut Rt, value: Value) -> PyResult<isize> {
    if value.is_none() || value.is_missing() {
        return Ok(-1);
    }
    if !value.is_int_or_bool() && rt.type_of(value).slot(objects::Slot::Index).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "argument should be integer or None, not '{}'",
                rt.type_name(value)
            ),
        ));
    }
    number::index_isize(rt, value, Some(Exc::OverflowError))
}

pub(super) fn unsupported(rt: &mut Rt, message: &str) -> Raised {
    let class = ty(rt, &UNSUPPORTED_OPERATION);
    rt.raise_class(class, message.to_owned())
}

pub(super) fn closed_error(rt: &mut Rt) -> Raised {
    rt.raise(Exc::ValueError, "I/O operation on closed file.")
}

pub(super) fn check_closed(rt: &mut Rt, this: Value) -> PyResult<()> {
    let closed = getattr(rt, this, "closed")?;
    if number::truthy(rt, closed)? {
        Err(closed_error(rt))
    } else {
        Ok(())
    }
}

pub(super) fn mark_closed(rt: &Rt, this: Value) {
    rt.fields(this).expect("I/O fields").set(rt, 1, Value::TRUE);
}

/// The interned name `closed`, which `IOBase`'s finalizer reads.
pub(super) fn closed_name(rt: &mut Rt) -> PyResult<Gc<string::Str>> {
    let name = intern::intern_static(rt, "closed")?;
    Ok(Gc::<string::Str>::downcast(name).expect("interned names are str"))
}

/// Whether reading `object.closed` runs `owner`'s own native `closed` descriptor and nothing
/// else: attribute access is the generic one, and the class's lookup finds that very data
/// descriptor, which an instance dictionary cannot shadow.
pub(super) fn reads_native_closed(
    rt: &Rt,
    object: Value,
    name: Gc<string::Str>,
    owner: Gc<Type>,
) -> bool {
    let class = rt.type_of(object);
    class.slot(Slot::GetAttribute) == rt.ty(BuiltinType::Object).slot(Slot::GetAttribute)
        && mro::own_attribute(owner, name).is_some_and(|descriptor| {
            mro::lookup_cached(rt, class, name) == Some(descriptor)
                && slots::is_data_descriptor(rt, descriptor)
        })
}

/// Whether `object` is closed for good as `IOBase`'s finalizer would see it.
///
/// That is a plain `IOBase` subclass instance (no native stream state) whose `closed` is
/// `IOBase`'s own flag, and the
/// flag is set. Nothing clears it again: only `__new__` writes it open for such an instance.
pub(super) fn base_closed_for_good(rt: &mut Rt, object: Value, name: Gc<string::Str>) -> bool {
    let io_base = ty(rt, &IO_BASE);
    base::is_plain(object)
        && reads_native_closed(rt, object, name, io_base)
        && rt.fields(object).expect("I/O fields").get(1) == Value::TRUE
}

/// Whether `this` was queued for finalization already: its finalizer is running or has run,
/// so withdrawing it is moot.
pub(super) fn finalized(this: Value) -> bool {
    objects::object_of(this).is_some_and(|object| {
        // SAFETY: the receiver of a native call is live; reading its non-moving header
        // neither allocates nor runs Python.
        unsafe { object.as_ref() }
            .flags()
            .contains(abi::GcFlags::FINALIZED)
    })
}

/// Withdraws `this`, closed for good, from finalization while its class's `__del__` is still
/// `IOBase`'s: that finalizer reads `closed` and returns, so a dead closed stream is freed by
/// the first collection that finds it, as CPython's reference counting frees it, instead of
/// being kept, with what it reaches, for one more cycle.
pub(super) fn withdraw_finalizer(rt: &mut Rt, this: Value) {
    let io_base = ty(rt, &IO_BASE);
    objects::finalize::withdraw_native_finalizer(rt, this, io_base);
}

/// Set once a stream withdrew from finalization because a native layer under it (a `FileIO`,
/// a buffered stream) was closed ([`closed_until_reinit`]): reinitializing such a layer then
/// registers the streams over it again ([`reregister_streams_over`]).
static INNER_RELIED: StateKey = StateKey::new("_io.inner_relied");

/// The deepest chain of layers [`closed_until_reinit`] follows (a text wrapper over a
/// buffered stream over a raw stream, with room for one more).
const LAYER_DEPTH: usize = 4;

/// Whether `object` is closed as `IOBase`'s finalizer reads it, `closed` true, and stays so
/// until something reinitializes it or a native layer under it: a plain `IOBase` subclass
/// instance closed for good ([`base_closed_for_good`]), a `FileIO` without a descriptor, or a
/// buffered stream or text wrapper over such a layer, each read through its own native
/// `closed`, and each native one marked closed by its `close()` ([`mark_closed`]). Only
/// `__init__` clears that mark, and it registers the streams over a layer it reopens again
/// ([`reregister_streams_over`]), so a stream may withdraw while the layers under it are
/// closed ([`withdraw_over`]).
pub(super) fn closed_until_reinit(rt: &mut Rt, object: Value, name: Gc<string::Str>) -> bool {
    let mut layer = object;
    for _ in 0..LAYER_DEPTH {
        if base_closed_for_good(rt, layer, name) {
            return true;
        }
        if !marked_closed(rt, layer) {
            return false;
        }
        if file::is_closed(layer) {
            let file_io = ty(rt, &file::FILE_IO);
            return reads_native_closed(rt, layer, name, file_io);
        }
        let Some((inner, native)) = buffered::inner_layer(rt, layer)
            .or_else(|| text::inner_layer(rt, layer))
        else {
            return false;
        };
        if !reads_native_closed(rt, layer, name, native) {
            return false;
        }
        layer = inner;
    }
    false
}

/// After `this` (a buffered stream or text wrapper read through its own native `closed`)
/// closed successfully: withdraws it from finalization when the layer under it, `inner`, is
/// closed until reinitialized ([`closed_until_reinit`]), as its finalizer could only find it
/// closed.
pub(super) fn withdraw_over(rt: &mut Rt, this: Value, inner: Value) -> PyResult<()> {
    let name = closed_name(rt)?;
    if !closed_until_reinit(rt, inner, name) {
        return Ok(());
    }
    if !base::is_plain(inner) {
        // SAFETY: native I/O methods receive the runtime embedded in a live VmThread.
        let vm = unsafe { VmThread::from_rt(rt) };
        if vm.state(&INNER_RELIED).is_unbound() {
            vm.set_state(&INNER_RELIED, Value::TRUE);
        }
    }
    withdraw_finalizer(rt, this);
    Ok(())
}

/// After `this`, a native layer, was reinitialized: registers for finalization again every
/// buffered stream or text wrapper over it (through any layers) whose class has a finalizer,
/// in case one withdrew while `this` was closed ([`withdraw_over`]); its finalizer could
/// find it open now. A full collection first frees the streams over it that are already
/// dead: they died closed, so their finalizers would have done nothing (CPython frees them
/// by reference counting). Costs nothing until a stream withdrew over a native layer.
pub(super) fn reregister_streams_over(rt: &mut Rt, this: Value) {
    // SAFETY: native I/O methods receive the runtime embedded in a live VmThread.
    if unsafe { VmThread::from_rt(rt) }.state(&INNER_RELIED).is_unbound() {
        return;
    }
    rt.collect();
    let mut streams = Vec::new();
    rt.heap().visit_objects(|object| {
        // SAFETY: the heap visits allocated objects; boxing one neither allocates nor runs
        // Python.
        let value = unsafe { rt.box_object(object) };
        if buffered::is_buffered(value) || text::is_wrapper(value) {
            streams.push(value);
        }
    });
    // Registration neither allocates nor collects, so the values stay valid.
    for stream in streams {
        let mut layer = stream;
        for _ in 0..LAYER_DEPTH {
            let Some(inner) = buffered::raw_of(layer).or_else(|| text::buffer_of(layer)) else {
                break;
            };
            if inner == this {
                if rt.type_of(stream).has_flags(TypeFlags::HAS_FINALIZER) {
                    rt.register_finalizer(stream);
                }
                break;
            }
            layer = inner;
        }
    }
}

/// Whether the I/O object `this` was marked closed by its `close()` ([`mark_closed`]) and
/// not reinitialized since; false for any other object.
pub(super) fn marked_closed(rt: &Rt, this: Value) -> bool {
    rt.fields(this).is_some_and(|fields| fields.get(1) == Value::TRUE)
}

pub(super) fn mark_open(rt: &Rt, this: Value) {
    rt.fields(this)
        .expect("I/O fields")
        .set(rt, 1, Value::FALSE);
}

pub(super) fn bind<const N: usize>(
    rt: &mut Rt,
    name: &str,
    args: &[Value],
    names: Value,
    parameters: [&str; N],
    required: usize,
    max_positional: usize,
) -> PyResult<[Value; N]> {
    let keys = Gc::<tuple::Tuple>::downcast(names);
    let keywords = keys.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if positional > max_positional {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes at most {max_positional} positional arguments ({positional} given)"
            ),
        ));
    }
    if args.len() > N {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes at most {N} arguments ({} given)",
                args.len()
            ),
        ));
    }
    let mut values = Value::padded::<N>(&args[..positional]);
    for index in 0..keywords {
        let key = tuple::item(keys.expect("keyword names"), index);
        let Some(slot) = parameters
            .iter()
            .position(|name| crate::module::name_is(key, name))
        else {
            let key = Gc::<string::Str>::downcast(key).expect("keyword string");
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "'{key}' is an invalid keyword argument for {name}()",
                    key = *key
                ),
            ));
        };
        if !values[slot].is_missing() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument for {name}() given by name ('{}') and position ({})",
                    parameters[slot],
                    slot + 1
                ),
            ));
        }
        values[slot] = args[positional + index];
    }
    for index in 0..required {
        if values[index].is_missing() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{name}() missing required argument '{}' (pos {})",
                    parameters[index],
                    index + 1
                ),
            ));
        }
    }
    Ok(values)
}
