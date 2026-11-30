//! Native `mmap`: memory-mapped files and anonymous memory over `mmap(2)`.
//!
//! An `mmap.mmap` owns its mapping through a reference-counted [`Mapping`], shared with the
//! leases of its buffer exports: a memoryview that outlives the object (in any collection
//! order) keeps the pages mapped, and the last owner unmaps them. While an export is
//! active, `close()` and `resize()` raise `BufferError`, as in CPython. The duplicated
//! descriptor (`trackfd=True`) is closed by `close()` or when the object is collected; CPython
//! warns about neither, and neither does x2.
//!
//! `resize()` needs `mremap(2)`: Linux has it; on macOS it raises CPython's `SystemError`.
//! Iteration yields one-byte `bytes` objects (CPython's `sq_item`), while indexing yields
//! integers; x2 has no separate `sq_item` slot, so the type defines `__iter__`.

use core::cell::{Cell, RefCell};
use core::ffi::c_int;
use core::{mem, ptr, slice as raw_slice};
use std::rc::Rc;

use abi::Value;
use gc::Tracer;
use objects::buffer::{
    self, BufferAccess, BufferExport, BufferFlags, BufferLease, BufferProcs, ExportCounter,
};
use objects::slice::{self, Slice};
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, Type, TypeFlags, bytes, int,
    native, number, seqiter, string, typeops,
};
use vm::{TypeKey, VmThread};

use super::clinic;

/// Registry identity of `mmap.mmap`.
pub static MMAP: TypeKey = TypeKey::new("mmap.mmap");
/// Registry identity of the private sequence an `mmap` iterates over.
pub static MMAP_ITEMS: TypeKey = TypeKey::new("mmap._items");

/// `ACCESS_*`: how the mapping may be used.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Access {
    Default,
    Read,
    Write,
    Copy,
}

impl Access {
    const fn name(self) -> &'static str {
        match self {
            Self::Default => "ACCESS_DEFAULT",
            Self::Read => "ACCESS_READ",
            Self::Write => "ACCESS_WRITE",
            Self::Copy => "ACCESS_COPY",
        }
    }
}

/// The mapped pages; unmapped when the last owner (the object or an export lease) drops it.
struct Mapping {
    data: Cell<*mut u8>,
    size: Cell<usize>,
}

impl Mapping {
    /// The mapped bytes.
    ///
    /// # Safety
    /// No `&mut` to the pages is live and the mapping is not resized while the slice is used.
    const unsafe fn bytes(&self) -> &[u8] {
        // SAFETY: caller contract; the pages stay mapped while `self` lives.
        unsafe { raw_slice::from_raw_parts(self.data.get(), self.size.get()) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the pages were mapped by `mmap` (or `mremap`) with this size, and nothing
        // else refers to them once the last owner is gone.
        unsafe { libc::munmap(self.data.get().cast(), self.size.get()) };
    }
}

/// An export's pin: the pages, and the object's export count.
struct MapLease {
    _mapping: Rc<Mapping>,
    _counter: Rc<dyn BufferLease>,
}

// SAFETY: both fields own native resources only, with no GC references.
unsafe impl BufferLease for MapLease {}

/// The payload of an `mmap.mmap`.
struct Mmap {
    mapping: RefCell<Option<Rc<Mapping>>>,
    exports: Rc<ExportCounter>,
    pos: Cell<usize>,
    offset: i64,
    fd: Cell<c_int>,
    access: Access,
    trackfd: bool,
    /// The `mmap(2)` flags the mapping was made with (`MAP_ANON` for an anonymous one).
    #[cfg_attr(
        not(target_os = "linux"),
        expect(dead_code, reason = "read by the Linux-only `set_name` and `resize`")
    )]
    flags: c_int,
}

// SAFETY: no GC references; destruction unmaps (through `Mapping`) and closes the descriptor.
unsafe impl native::NativeObject for Mmap {}

impl Drop for Mmap {
    fn drop(&mut self) {
        let fd = self.fd.get();
        if fd >= 0 {
            // SAFETY: the descriptor is this object's own duplicate.
            unsafe { libc::close(fd) };
        }
    }
}

/// The private sequence `iter(mmap)` walks: item `i` is `mmap[i:i+1]`.
struct Items {
    owner: Value,
}

// SAFETY: the one GC edge is reported; destruction touches nothing.
unsafe impl native::NativeObject for Items {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.owner);
    }
}

// ---------------------------------------------------------------------------------------
// Helpers.

fn payload<'a>(rt: &mut Rt, this: &'a Value) -> PyResult<&'a Mmap> {
    native::get::<Mmap>(this).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!("invalid native payload for '{}'", rt.type_name(*this)),
        )
    })
}

/// CPython's `CHECK_VALID`: the mapping, or `ValueError` once closed.
fn valid(rt: &mut Rt, object: &Mmap) -> PyResult<Rc<Mapping>> {
    object
        .mapping
        .borrow()
        .clone()
        .ok_or_else(|| rt.raise(Exc::ValueError, "mmap closed or invalid"))
}

/// CPython's `is_writable`.
fn writable(rt: &mut Rt, object: &Mmap) -> PyResult<()> {
    if object.access == Access::Read {
        Err(rt.raise(Exc::TypeError, "mmap can't modify a readonly memory map."))
    } else {
        Ok(())
    }
}

fn errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn os_error(rt: &mut Rt) -> objects::Raised {
    let number = errno();
    crate::stdlib::posix::fd::raise_errno(rt, number, Value::NONE)
}

fn is_index(rt: &Rt, value: Value) -> bool {
    value.is_int_or_bool() || rt.type_of(value).slot(Slot::Index).is_some()
}

/// A `Py_ssize_t` argument (`n`).
fn ssize(rt: &mut Rt, value: Value) -> PyResult<isize> {
    let value = number::index(rt, value)?;
    int::to_i64(value)
        .and_then(|value| isize::try_from(value).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C ssize_t",
            )
        })
}

/// An optional `Py_ssize_t` argument: `default` when absent or `None`.
fn optional_ssize(rt: &mut Rt, value: Option<&Value>, default: isize) -> PyResult<isize> {
    match value {
        Some(&value) if !value.is_none() => ssize(rt, value),
        _ => Ok(default),
    }
}

/// A C `int` argument (`i`).
fn c_int_arg(rt: &mut Rt, value: Value) -> PyResult<c_int> {
    let value = number::index(rt, value)?;
    match int::to_i64(value).map(c_int::try_from) {
        Some(Ok(number)) => Ok(number),
        _ if int::is_negative(value) => {
            Err(rt.raise(Exc::OverflowError, "signed integer is less than minimum"))
        }
        _ => Err(rt.raise(Exc::OverflowError, "signed integer is greater than maximum")),
    }
}

/// A C `int` argument converted the way clinic's `int` converter does.
fn clinic_int(rt: &mut Rt, value: Value) -> PyResult<c_int> {
    let value = number::index(rt, value)?;
    int::to_i64(value)
        .and_then(|value| c_int::try_from(value).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })
}

const fn small(value: usize) -> Value {
    Value::int(value as i64).expect("mapping sizes fit an immediate int")
}

fn new_bytes(rt: &mut Rt, data: &[u8]) -> PyResult<Value> {
    bytes::from_bytes(rt, data)
}

// ---------------------------------------------------------------------------------------
// Construction.

const NEW_PARAMS: [&str; 7] = [
    "fileno", "length", "flags", "prot", "access", "offset", "trackfd",
];

/// `PyArg_ParseTupleAndKeywords("in|iiiL$p")` binding, with its messages.
fn bind_new(rt: &mut Rt, args: &[Value], names: Value) -> PyResult<[Value; 7]> {
    let names = Gc::<Tuple>::downcast(names);
    let keywords = names.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if positional > 6 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("function takes at most 6 positional arguments ({positional} given)"),
        ));
    }
    let mut values = Value::padded::<7>(&args[..positional]);
    for index in 0..keywords {
        let keyword = tuple::item(names.expect("keyword names"), index);
        let text = Gc::<Str>::downcast(keyword).map_or_else(String::new, |text| text.to_string());
        let Some(slot) = NEW_PARAMS.iter().position(|&name| name == text) else {
            return Err(rt.raise(
                Exc::TypeError,
                format!("this function got an unexpected keyword argument '{text}'"),
            ));
        };
        if slot < positional {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument for function given by name ('{text}') and position ({})",
                    slot + 1
                ),
            ));
        }
        values[slot] = args[positional + index];
    }
    for (index, name) in NEW_PARAMS.iter().enumerate().take(2) {
        if values[index].is_missing() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "function missing required argument '{name}' (pos {})",
                    index + 1
                ),
            ));
        }
    }
    Ok(values)
}

/// A C `long long` argument (`L`).
fn long_long(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let value = number::index(rt, value)?;
    int::to_i64(value).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long long",
        )
    })
}

fn mmap_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("mmap class");
    let [fileno, length, flags, prot, access, offset, trackfd] = bind_new(rt, args, names)?;
    let fd = c_int_arg(rt, fileno)?;
    let length = ssize(rt, length)?;
    let mut flags = if flags.is_missing() {
        libc::MAP_SHARED
    } else {
        c_int_arg(rt, flags)?
    };
    let mut prot = if prot.is_missing() {
        libc::PROT_WRITE | libc::PROT_READ
    } else {
        c_int_arg(rt, prot)?
    };
    let access = if access.is_missing() {
        0
    } else {
        c_int_arg(rt, access)?
    };
    let offset = if offset.is_missing() {
        0
    } else {
        long_long(rt, offset)?
    };
    let trackfd = trackfd.is_missing() || number::truthy(rt, trackfd)?;
    if length < 0 {
        return Err(rt.raise(Exc::OverflowError, "memory mapped length must be positive"));
    }
    if offset < 0 {
        return Err(rt.raise(Exc::OverflowError, "memory mapped offset must be positive"));
    }
    if access != 0 && (flags != libc::MAP_SHARED || prot != (libc::PROT_WRITE | libc::PROT_READ)) {
        return Err(rt.raise(
            Exc::ValueError,
            "mmap can't specify both access and flags, prot.",
        ));
    }
    let access = match access {
        1 => {
            flags = libc::MAP_SHARED;
            prot = libc::PROT_READ;
            Access::Read
        }
        2 => {
            flags = libc::MAP_SHARED;
            prot = libc::PROT_READ | libc::PROT_WRITE;
            Access::Write
        }
        3 => {
            flags = libc::MAP_PRIVATE;
            prot = libc::PROT_READ | libc::PROT_WRITE;
            Access::Copy
        }
        0 if prot & libc::PROT_READ != 0 && prot & libc::PROT_WRITE != 0 => Access::Default,
        0 if prot & libc::PROT_WRITE != 0 => Access::Write,
        0 => Access::Read,
        _ => return Err(rt.raise(Exc::ValueError, "mmap invalid access parameter.")),
    };
    let audit_args = [
        Value::int(i64::from(fd)).expect("C int"),
        small(length as usize),
        Value::int(access as i64).expect("access"),
        int::from_i64(rt, offset)?,
    ];
    // SAFETY: native methods receive their VmThread's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    crate::sys::audit(vm, "mmap.__new__", &audit_args)?;
    let mut size = length as usize;
    if fd != -1 {
        #[cfg(target_os = "macos")]
        // SAFETY: `F_FULLFSYNC` takes no argument; an invalid descriptor only fails.
        unsafe {
            libc::fcntl(fd, libc::F_FULLFSYNC);
        }
        // SAFETY: plain C storage, filled by `fstat`.
        let mut status: libc::stat = unsafe { mem::zeroed() };
        // SAFETY: `status` is writable.
        let regular = unsafe { libc::fstat(fd, &raw mut status) } == 0
            && status.st_mode & libc::S_IFMT == libc::S_IFREG;
        if regular {
            let file_size = status.st_size;
            if size == 0 {
                if file_size == 0 {
                    return Err(rt.raise(Exc::ValueError, "cannot mmap an empty file"));
                }
                if offset >= file_size {
                    return Err(rt.raise(Exc::ValueError, "mmap offset is greater than file size"));
                }
                size = usize::try_from(file_size - offset)
                    .map_err(|_| rt.raise(Exc::OverflowError, "mmap length is too large"))?;
            } else if offset > file_size || ((file_size - offset) as u64) < size as u64 {
                return Err(rt.raise(Exc::ValueError, "mmap length is greater than file size"));
            }
        }
    }
    let (map_fd, own_fd) = if fd == -1 {
        flags |= libc::MAP_ANON;
        (-1, -1)
    } else if trackfd {
        // SAFETY: duplicating a descriptor has no memory-safety preconditions.
        let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if duplicate == -1 {
            return Err(os_error(rt));
        }
        (fd, duplicate)
    } else {
        (fd, -1)
    };
    // SAFETY: a fresh mapping chosen by the kernel; the arguments are plain integers.
    let data = unsafe { libc::mmap(ptr::null_mut(), size, prot, flags, map_fd, offset) };
    if data == libc::MAP_FAILED {
        let error = os_error(rt);
        if own_fd >= 0 {
            // SAFETY: our own duplicate.
            unsafe { libc::close(own_fd) };
        }
        return Err(error);
    }
    let mapping = Rc::new(Mapping {
        data: Cell::new(data.cast()),
        size: Cell::new(size),
    });
    native::alloc(
        rt,
        class,
        Mmap {
            mapping: RefCell::new(Some(mapping)),
            exports: Rc::new(ExportCounter::new()),
            pos: Cell::new(0),
            offset,
            fd: Cell::new(own_fd),
            access,
            trackfd,
            flags,
        },
    )
}

// ---------------------------------------------------------------------------------------
// Methods.

fn close(rt: &mut Rt, this: Value, from_frame: bool) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    // Unreachable views are collected first (ADR 0120).
    // SAFETY: this body holds only its receiver; the certificate is the dispatch's.
    if unsafe { object.exports.held_from_frame(rt, from_frame) } > 0 {
        return Err(rt.raise(Exc::BufferError, "cannot close exported pointers exist"));
    }
    let fd = object.fd.replace(-1);
    if fd >= 0 {
        // SAFETY: our own duplicate, closed once (the cell now holds -1).
        unsafe { libc::close(fd) };
    }
    drop(object.mapping.borrow_mut().take());
    Ok(Value::NONE)
}

fn closed(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    Ok(Value::from_bool(object.mapping.borrow().is_none()))
}

/// `find`/`rfind`: the lowest (highest, `reverse`) index of `needle` in `[start, end)`.
fn search(rt: &mut Rt, this: Value, args: &[Value], reverse: bool) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    let needle = buffer::to_vec(rt, args[0])?;
    let start = args.get(1).copied().filter(|value| !value.is_none());
    // CPython's `find`/`rfind` read `end` only when `start` is given: with
    // `start=None` any `end` (even a non-integer) is ignored.
    let end = args
        .get(2)
        .copied()
        .filter(|value| start.is_some() && !value.is_none());
    let start = start.map(|value| ssize(rt, value)).transpose()?;
    let end = end.map(|value| ssize(rt, value)).transpose()?;
    let mapping = valid(rt, object)?;
    let size = mapping.size.get() as isize;
    // `mmap_gfind`: a negative bound counts from the end; only `end` is capped at the size,
    // so a `start` past it finds nothing, not even b''.
    let start = start.unwrap_or_else(|| object.pos.get() as isize);
    let start = (if start < 0 { start + size } else { start }).max(0) as usize;
    let end = end.unwrap_or(size);
    let end = (if end < 0 { end + size } else { end }).clamp(0, size) as usize;
    // SAFETY: nothing writes the pages during the search.
    let data = unsafe { mapping.bytes() };
    let found = if start > end || end - start < needle.len() {
        None
    } else {
        // The byte-string searchers of `bytes.find`/`rfind` (raw bytes, any content).
        let window = &data[start..end];
        if reverse {
            xutf::rfind::<xutf::Utf8>(window, &needle)
        } else {
            xutf::find::<xutf::Utf8>(window, &needle)
        }
        .map(|index| start + index)
    };
    Ok(found.map_or_else(|| Value::int(-1).expect("-1"), small))
}

fn find(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    search(rt, this, args, false)
}

fn rfind(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    search(rt, this, args, true)
}

/// `flush(offset=0, size=<the mapping's size>, /, *, flags=MS_SYNC)`.
const FLUSH: clinic::Signature = clinic::Signature {
    name: "flush",
    qualified: "mmap.flush",
    params: &["offset", "size", "flags"],
    positional_only: 2,
    positional: 2,
    required: 0,
};

fn flush(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if args.len() > FLUSH.params.len() {
        return Err(rt.raise(
            Exc::TypeError,
            format!("flush() takes at most 3 arguments ({} given)", args.len()),
        ));
    }
    let [offset, size, flags] = clinic::bind(rt, &FLUSH, args, names)?;
    let object = payload(rt, &this)?;
    let offset = clinic::ssize(rt, offset, 0)?;
    let size = clinic::ssize(rt, size, -1)?;
    let flags = match clinic::c_int(rt, flags, 0)? {
        0 => libc::MS_SYNC,
        flags => flags,
    };
    let mapping = valid(rt, object)?;
    let total = mapping.size.get() as isize;
    let size = if size == -1 { total - offset } else { size };
    if size < 0 || offset < 0 || total - offset < size {
        return Err(rt.raise(Exc::ValueError, "flush values out of range"));
    }
    if matches!(object.access, Access::Read | Access::Copy) {
        return Ok(Value::NONE);
    }
    // SAFETY: `[offset, offset + size)` lies inside the mapping (checked above).
    let synced = unsafe {
        libc::msync(
            mapping.data.get().add(offset as usize).cast(),
            size as usize,
            flags,
        )
    };
    if synced != 0 {
        return Err(os_error(rt));
    }
    Ok(Value::NONE)
}

fn madvise(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    let option = clinic_int(rt, args[0])?;
    let start = optional_ssize(rt, args.get(1), 0)?;
    let length = args.get(2).copied().filter(|value| !value.is_none());
    let length = length.map(|value| ssize(rt, value)).transpose()?;
    let mapping = valid(rt, object)?;
    let size = mapping.size.get() as isize;
    let mut length = length.unwrap_or(size);
    if start < 0 || start >= size {
        return Err(rt.raise(Exc::ValueError, "madvise start out of bounds"));
    }
    if length < 0 {
        return Err(rt.raise(Exc::ValueError, "madvise length invalid"));
    }
    if isize::MAX - start < length {
        return Err(rt.raise(Exc::OverflowError, "madvise length too large"));
    }
    if start + length > size {
        length = size - start;
    }
    // SAFETY: `[start, start + length)` lies inside the mapping (clamped above).
    let advised = unsafe {
        libc::madvise(
            mapping.data.get().add(start as usize).cast(),
            length as usize,
            option,
        )
    };
    if advised != 0 {
        return Err(os_error(rt));
    }
    Ok(Value::NONE)
}

fn move_bytes(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    let dest = ssize(rt, args[0])?;
    let src = ssize(rt, args[1])?;
    let count = ssize(rt, args[2])?;
    let mapping = valid(rt, object)?;
    writable(rt, object)?;
    let size = mapping.size.get() as isize;
    if dest < 0 || src < 0 || count < 0 || size - dest < count || size - src < count {
        return Err(rt.raise(
            Exc::ValueError,
            "source, destination, or count out of range",
        ));
    }
    // SAFETY: both ranges lie inside the mapping (checked above); `copy` allows overlap.
    unsafe {
        let data = mapping.data.get();
        ptr::copy(
            data.add(src as usize),
            data.add(dest as usize),
            count as usize,
        );
    }
    Ok(Value::NONE)
}

fn read(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    let wanted = match args.first() {
        Some(&value) if !value.is_none() => {
            if !is_index(rt, value) {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "argument should be integer or None, not '{}'",
                        rt.type_name(value)
                    ),
                ));
            }
            number::index_isize(rt, value, Some(Exc::OverflowError))?
        }
        _ => -1,
    };
    let mapping = valid(rt, object)?;
    let pos = object.pos.get();
    let remaining = mapping.size.get().saturating_sub(pos);
    let count = usize::try_from(wanted).map_or(remaining, |wanted| wanted.min(remaining));
    // SAFETY: nothing writes the pages while the bytes are copied.
    let data = unsafe { mapping.bytes() };
    let result = new_bytes(rt, &data[pos.min(data.len())..pos.min(data.len()) + count])?;
    object.pos.set(pos + count);
    Ok(result)
}

fn read_byte(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    let mapping = valid(rt, object)?;
    let pos = object.pos.get();
    if pos >= mapping.size.get() {
        return Err(rt.raise(Exc::ValueError, "read byte out of range"));
    }
    // SAFETY: `pos` is inside the mapping.
    let byte = unsafe { mapping.data.get().add(pos).read() };
    object.pos.set(pos + 1);
    Ok(small(usize::from(byte)))
}

fn readline(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    let mapping = valid(rt, object)?;
    // SAFETY: nothing writes the pages while the line is copied.
    let data = unsafe { mapping.bytes() };
    let pos = object.pos.get().min(data.len());
    let end = data[pos..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(data.len(), |index| pos + index + 1);
    let result = new_bytes(rt, &data[pos..end])?;
    object.pos.set(end);
    Ok(result)
}

/// `set_name(name, /)`: CPython annotates anonymous maps only on Linux
/// (`prctl(PR_SET_VMA_ANON_NAME)`, whose failure it ignores, as a kernel without
/// `CONFIG_ANON_VMA_NAME` fails it); elsewhere the name is validated and annotation is
/// reported unsupported.
fn set_name(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    let Some(text) = Gc::<Str>::downcast(name) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "set_name() argument must be str, not {}",
                rt.arg_type_name(name)
            ),
        ));
    };
    if string::code_points(text).any(|code| (0xd800..=0xdfff).contains(&code)) {
        let codec = objects::intern::intern_static(rt, "utf-8")?;
        string::encode_builtin(rt, text, codec, Value::MISSING)?;
    }
    if string::code_points(text).any(|code| code == 0) {
        return Err(rt.raise(Exc::ValueError, "embedded null character"));
    }
    #[cfg(target_os = "linux")]
    {
        const PREFIX: &str = "cpython:mmap:";
        let object = payload(rt, &this)?;
        let name = text.to_string();
        if name.len() + PREFIX.len() > 79 {
            return Err(rt.raise(Exc::ValueError, "name is too long"));
        }
        if object.flags & libc::MAP_ANON == 0 {
            return Err(rt.raise(
                Exc::ValueError,
                "Cannot set annotation on non-anonymous mappings",
            ));
        }
        let mapping = valid(rt, object)?;
        let label = std::ffi::CString::new(format!("{PREFIX}{name}")).expect("no NUL");
        // SAFETY: the range is this live mapping and the label a NUL-terminated string the
        // kernel copies; a kernel without the option fails with EINVAL, which CPython ignores.
        unsafe {
            libc::prctl(
                libc::PR_SET_VMA,
                libc::PR_SET_VMA_ANON_NAME as libc::c_ulong,
                mapping.data.get() as libc::c_ulong,
                mapping.size.get() as libc::c_ulong,
                label.as_ptr() as libc::c_ulong,
            );
        }
        Ok(Value::NONE)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = this;
        Err(rt.raise(
            Exc::NotImplementedError,
            "Annotation of mmap is not supported on this platform",
        ))
    }
}

#[cfg(target_os = "linux")]
fn resize(rt: &mut Rt, this: Value, size: Value, from_frame: bool) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    let mapping = valid(rt, object)?;
    let new_size = ssize(rt, size)?;
    // SAFETY: past the conversion this body holds only its receiver and Rust data; the
    // certificate is the dispatch's.
    if unsafe { object.exports.held_from_frame(rt, from_frame) } > 0 {
        return Err(rt.raise(
            Exc::BufferError,
            "mmap can't resize with extant buffers exported.",
        ));
    }
    if !object.trackfd {
        return Err(rt.raise(Exc::ValueError, "mmap can't resize with trackfd=False."));
    }
    if !matches!(object.access, Access::Write | Access::Default) {
        return Err(rt.raise(
            Exc::TypeError,
            "mmap can't resize a readonly or copy-on-write memory map.",
        ));
    }
    if new_size < 0 || (isize::MAX as i64) - (new_size as i64) < object.offset {
        return Err(rt.raise(Exc::ValueError, "new size out of range"));
    }
    // Linux cannot grow a shared anonymous mapping (kernel bug 8691); CPython refuses it.
    if object.fd.get() == -1
        && object.flags & libc::MAP_PRIVATE == 0
        && new_size as usize > mapping.size.get()
    {
        return Err(rt.raise(
            Exc::ValueError,
            "mmap: can't expand a shared anonymous mapping",
        ));
    }
    remap(rt, object, &mapping, new_size as usize)
}

/// Grows or shrinks the mapping (and the file behind it) with `mremap(2)`.
#[cfg(target_os = "linux")]
fn remap(rt: &mut Rt, object: &Mmap, mapping: &Mapping, new_size: usize) -> PyResult<Value> {
    let fd = object.fd.get();
    // SAFETY: truncating our own descriptor's file has no memory-safety preconditions.
    if fd != -1 && unsafe { libc::ftruncate(fd, object.offset + new_size as i64) } == -1 {
        return Err(os_error(rt));
    }
    // SAFETY: the old range is this mapping; no export pins it (checked by the caller), and
    // the only other owner is the caller's clone, which reads the new address afterwards.
    let moved = unsafe {
        libc::mremap(
            mapping.data.get().cast(),
            mapping.size.get(),
            new_size,
            libc::MREMAP_MAYMOVE,
        )
    };
    if moved == libc::MAP_FAILED {
        return Err(os_error(rt));
    }
    mapping.data.set(moved.cast());
    mapping.size.set(new_size);
    Ok(Value::NONE)
}

fn seek(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    let distance = ssize(rt, args[0])?;
    let whence = match args.get(1) {
        Some(&value) => clinic_int(rt, value)?,
        None => 0,
    };
    let mapping = valid(rt, object)?;
    let size = mapping.size.get() as isize;
    let target = match whence {
        0 => Some(distance),
        1 => (object.pos.get() as isize).checked_add(distance),
        2 => size.checked_add(distance),
        _ => return Err(rt.raise(Exc::ValueError, "unknown seek type")),
    };
    let Some(target) = target.filter(|&target| (0..=size).contains(&target)) else {
        return Err(rt.raise(Exc::ValueError, "seek out of range"));
    };
    object.pos.set(target as usize);
    Ok(small(target as usize))
}

const fn seekable(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(Value::TRUE)
}

/// The file's size; an anonymous map reports its own length, and a map that does not
/// track its descriptor has no size to report.
fn size(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    let mapping = valid(rt, object)?;
    if object.fd.get() == -1 {
        if object.trackfd {
            return Ok(small(mapping.size.get()));
        }
        return Err(rt.raise(Exc::ValueError, "can't get size with trackfd=False"));
    }
    // SAFETY: plain C storage, filled by `fstat`.
    let mut status: libc::stat = unsafe { mem::zeroed() };
    // SAFETY: `status` is writable; a closed or absent descriptor only fails.
    if unsafe { libc::fstat(object.fd.get(), &raw mut status) } != 0 {
        return Err(os_error(rt));
    }
    int::from_i64(rt, status.st_size)
}

fn tell(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    valid(rt, object)?;
    Ok(small(object.pos.get()))
}

fn write(rt: &mut Rt, this: Value, data: Value) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    let source = buffer::to_vec(rt, data)?;
    let mapping = valid(rt, object)?;
    writable(rt, object)?;
    let pos = object.pos.get();
    let size = mapping.size.get();
    if pos > size || size - pos < source.len() {
        return Err(rt.raise(Exc::ValueError, "data out of range"));
    }
    // SAFETY: `[pos, pos + len)` lies inside the mapping (checked above); the source is a
    // private copy.
    unsafe {
        ptr::copy_nonoverlapping(source.as_ptr(), mapping.data.get().add(pos), source.len());
    }
    object.pos.set(pos + source.len());
    Ok(small(source.len()))
}

fn write_byte(rt: &mut Rt, this: Value, byte: Value) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    let value = number::index(rt, byte)?;
    let byte = match int::to_i64(value) {
        Some(byte @ 0..=255) => byte as u8,
        _ if int::is_negative(value) => {
            return Err(rt.raise(
                Exc::OverflowError,
                "unsigned byte integer is less than minimum",
            ));
        }
        _ => {
            return Err(rt.raise(
                Exc::OverflowError,
                "unsigned byte integer is greater than maximum",
            ));
        }
    };
    let mapping = valid(rt, object)?;
    writable(rt, object)?;
    let pos = object.pos.get();
    if pos >= mapping.size.get() {
        return Err(rt.raise(Exc::ValueError, "write byte out of range"));
    }
    // SAFETY: `pos` is inside the mapping.
    unsafe { mapping.data.get().add(pos).write(byte) };
    object.pos.set(pos + 1);
    Ok(Value::NONE)
}

fn enter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    valid(rt, object)?;
    Ok(this)
}

fn exit(rt: &mut Rt, this: Value, _args: &[Value], from_frame: bool) -> PyResult<Value> {
    close(rt, this, from_frame)
}

fn length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    let mapping = valid(rt, object)?;
    Ok(small(mapping.size.get()))
}

fn getitem(rt: &mut Rt, this: Value, item: Value) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    valid(rt, object)?;
    if is_index(rt, item) {
        let index = number::index_isize(rt, item, Some(Exc::IndexError))?;
        // `__index__` may have closed or resized the map: CPython checks it again.
        let mapping = valid(rt, object)?;
        let size = mapping.size.get();
        let index = if index < 0 {
            index + size as isize
        } else {
            index
        };
        if !(0..size as isize).contains(&index) {
            return Err(rt.raise(Exc::IndexError, "mmap index out of range"));
        }
        // SAFETY: `index` is inside the mapping.
        let byte = unsafe { mapping.data.get().add(index as usize).read() };
        return Ok(small(usize::from(byte)));
    }
    let Some(range) = Gc::<Slice>::downcast(item) else {
        return Err(rt.raise(Exc::TypeError, "mmap indices must be integers"));
    };
    let (start, stop, step) = slice::unpack(rt, range)?;
    // The parts' `__index__` may have closed or resized the map: CPython checks it again.
    let mapping = valid(rt, object)?;
    let (start, _, step, count) = slice::normalize(start, stop, step, mapping.size.get());
    // SAFETY: nothing writes the pages while the selection is copied.
    let data = unsafe { mapping.bytes() };
    if step == 1 {
        let start = start as usize;
        return new_bytes(rt, &data[start..start + count]);
    }
    bytes::from_fn(rt, count, |out| {
        for (index, slot) in out.iter_mut().enumerate() {
            *slot = data[(start + index as isize * step) as usize];
        }
    })
}

/// `mmap[item] = value` (`Some`) or `del mmap[item]` (`None`).
fn assign(rt: &mut Rt, this: Value, item: Value, value: Option<Value>) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    valid(rt, object)?;
    writable(rt, object)?;
    if is_index(rt, item) {
        let index = number::index_isize(rt, item, Some(Exc::IndexError))?;
        let Some(value) = value else {
            return Err(rt.raise(Exc::TypeError, "mmap doesn't support item deletion"));
        };
        if !is_index(rt, value) {
            return Err(rt.raise(Exc::TypeError, "mmap item value must be an int"));
        }
        let byte = number::index_isize(rt, value, Some(Exc::TypeError))?;
        let Ok(byte) = u8::try_from(byte) else {
            return Err(rt.raise(Exc::ValueError, "mmap item value must be in range(0, 256)"));
        };
        // The conversions may have run code that resized or closed the map: CPython 3.15
        // checks the bounds only now, against the current size.
        let mapping = valid(rt, object)?;
        let size = mapping.size.get();
        let index = if index < 0 {
            index + size as isize
        } else {
            index
        };
        if !(0..size as isize).contains(&index) {
            return Err(rt.raise(Exc::IndexError, "mmap index out of range"));
        }
        // SAFETY: `index` is inside the mapping.
        unsafe { mapping.data.get().add(index as usize).write(byte) };
        return Ok(Value::NONE);
    }
    let Some(range) = Gc::<Slice>::downcast(item) else {
        return Err(rt.raise(Exc::TypeError, "mmap indices must be integer"));
    };
    let (start, stop, step) = slice::unpack(rt, range)?;
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "mmap object doesn't support slice deletion"));
    };
    let source = buffer::to_vec(rt, value)?;
    // Acquiring the buffer may have resized or closed the map; bounds use the current size.
    let mapping = valid(rt, object)?;
    let (start, _, step, count) = slice::normalize(start, stop, step, mapping.size.get());
    if source.len() != count {
        return Err(rt.raise(Exc::IndexError, "mmap slice assignment is wrong size"));
    }
    let data = mapping.data.get();
    for (index, &byte) in source.iter().enumerate() {
        // SAFETY: the normalized slice selects `count` positions inside the mapping.
        unsafe { data.offset(start + index as isize * step).write(byte) };
    }
    Ok(Value::NONE)
}

fn setitem(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    assign(rt, this, args[0], Some(args[1]))
}

fn delitem(rt: &mut Rt, this: Value, item: Value) -> PyResult<Value> {
    assign(rt, this, item, None)
}

fn iterate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    payload(rt, &this)?;
    // SAFETY: native methods receive their VmThread's runtime.
    let class = unsafe { VmThread::from_rt(rt) }
        .registered_type(&MMAP_ITEMS)
        .expect("mmap item type registered");
    let items = native::alloc(rt, class, Items { owner: this })?;
    seqiter::new_sequence_iterator(rt, items)
}

/// Item `index` of the iteration: `mmap[index:index + 1]`, CPython's `sq_item`.
fn item(rt: &mut Rt, this: Value, index: Value) -> PyResult<Value> {
    let owner = native::get::<Items>(&this).expect("mmap items").owner;
    let object = payload(rt, &owner)?;
    let mapping = valid(rt, object)?;
    let index = number::index_isize(rt, index, Some(Exc::IndexError))?;
    let Some(byte) = usize::try_from(index)
        .ok()
        .filter(|&index| index < mapping.size.get())
    else {
        return Err(rt.raise(Exc::IndexError, "mmap index out of range"));
    };
    // SAFETY: `byte` is inside the mapping.
    let value = unsafe { mapping.data.get().add(byte).read() };
    new_bytes(rt, &[value])
}

fn repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = payload(rt, &this)?;
    let class = rt.type_of(this);
    // SAFETY: native methods receive their VmThread's runtime.
    let exact = unsafe { VmThread::from_rt(rt) }.registered_type(&MMAP) == Some(class);
    let name = if exact {
        "mmap.mmap".to_owned()
    } else {
        rt.type_name(this).to_string()
    };
    let text = match object.mapping.borrow().as_ref() {
        None => format!("<{name} closed=True>"),
        Some(mapping) => format!(
            "<{name} closed=False, access={}, length={}, pos={}, offset={}>",
            object.access.name(),
            mapping.size.get(),
            object.pos.get(),
            object.offset
        ),
    };
    string::from_str(rt, &text)
}

/// The buffer export: the whole mapping, readonly for `ACCESS_READ`.
unsafe fn export(rt: &mut Rt, this: Value, _flags: BufferFlags) -> PyResult<BufferExport> {
    let object = payload(rt, &this)?;
    let mapping = valid(rt, object)?;
    let (data, size) = (mapping.data.get(), mapping.size.get());
    let access = if object.access == Access::Read {
        BufferAccess::ReadOnly
    } else {
        BufferAccess::Writable
    };
    let lease: Rc<dyn BufferLease> = Rc::new(MapLease {
        _mapping: mapping,
        _counter: ExportCounter::acquire(&object.exports),
    });
    // SAFETY: the lease owns the pages and counts the export, which blocks `close` and
    // `resize`, so the span stays mapped and unmoved while the export lives.
    Ok(unsafe { BufferExport::bytes(data, size, access, Some(lease)) })
}

static BUFFER_PROCS: BufferProcs = BufferProcs::new(export);

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(mmap_new)),
    MethodDef::method("close", NativeFn::NoArgsWithFrameOrigin(close)),
    MethodDef::getter("closed", closed),
    MethodDef::method(
        "find",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: find,
        },
    ),
    MethodDef::method(
        "rfind",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: rfind,
        },
    ),
    MethodDef::method("flush", NativeFn::Keywords(flush)),
    MethodDef::method(
        "madvise",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: madvise,
        },
    ),
    MethodDef::method(
        "move",
        NativeFn::Positional {
            min: 3,
            max: 3,
            f: move_bytes,
        },
    ),
    MethodDef::method(
        "read",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: read,
        },
    ),
    MethodDef::method("read_byte", NativeFn::NoArgs(read_byte)),
    MethodDef::method("readline", NativeFn::NoArgs(readline)),
    #[cfg(target_os = "linux")]
    MethodDef::method("resize", NativeFn::OneArgWithFrameOrigin(resize)),
    MethodDef::method(
        "seek",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: seek,
        },
    ),
    MethodDef::method("set_name", NativeFn::OneArg(set_name)),
    MethodDef::method("seekable", NativeFn::NoArgs(seekable)),
    MethodDef::method("size", NativeFn::NoArgs(size)),
    MethodDef::method("tell", NativeFn::NoArgs(tell)),
    MethodDef::method("write", NativeFn::OneArg(write)),
    MethodDef::method("write_byte", NativeFn::OneArg(write_byte)),
    MethodDef::method("__enter__", NativeFn::NoArgs(enter)),
    MethodDef::method(
        "__exit__",
        NativeFn::PositionalWithFrameOrigin {
            min: 3,
            max: 3,
            f: exit,
        },
    ),
    MethodDef::method("__len__", NativeFn::NoArgs(length)),
    MethodDef::method("__getitem__", NativeFn::OneArg(getitem)),
    MethodDef::method(
        "__setitem__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: setitem,
        },
    ),
    MethodDef::method("__delitem__", NativeFn::OneArg(delitem)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterate)),
    MethodDef::method("__repr__", NativeFn::NoArgs(repr)),
    MethodDef::method("__buffer__", NativeFn::OneArg(buffer::dunder_buffer))
        .with_doc("Return a buffer object that exposes the underlying memory of the object."),
    MethodDef::method(
        "__release_buffer__",
        NativeFn::OneArg(buffer::dunder_release_buffer),
    )
    .with_doc("Release the buffer object that exposes the underlying memory of the object."),
];

static ITEM_METHODS: &[MethodDef] = &[MethodDef::method("__getitem__", NativeFn::OneArg(item))];

const DOC: &str = "Windows: mmap(fileno, length[, tagname[, access[, offset[, trackfd]]]])\n\nMaps length \
bytes from the file specified by the file handle fileno,\nand returns a mmap object.  If length \
is larger than the current size\nof the file, the file is extended to contain length bytes.  If \
length\nis 0, the maximum length of the map is the current size of the file,\nexcept that if the \
file is empty Windows raises an exception (you cannot\ncreate an empty mapping on Windows).\n\n\
Unix: mmap(fileno, length[, flags[, prot[, access[, offset[, trackfd]]]]])\n\nMaps length bytes \
from the file specified by the file descriptor fileno,\nand returns a mmap object.  If length is \
0, the maximum length of the map\nwill be the current size of the file when mmap is called.\n\
flags specifies the nature of the mapping. MAP_PRIVATE creates a\nprivate copy-on-write mapping, \
so changes to the contents of the mmap\nobject will be private to this process, and MAP_SHARED \
creates a mapping\nthat's shared with all other processes mapping the same areas of the file.\n\
The default value is MAP_SHARED.\n\nTo map anonymous memory, pass -1 as the fileno (both \
versions).";

/// The platform's `PROT_*`, `MAP_*` and `MADV_*` names, as CPython 3.15 exports them.
#[cfg(target_os = "macos")]
const CONSTANTS: &[(&str, i64)] = &[
    ("PROT_EXEC", 4),
    ("PROT_READ", 1),
    ("PROT_WRITE", 2),
    ("MAP_SHARED", 1),
    ("MAP_PRIVATE", 2),
    ("MAP_ANON", 0x1000),
    ("MAP_ANONYMOUS", 0x1000),
    ("MAP_NORESERVE", 0x40),
    ("MAP_NOEXTEND", 0x100),
    ("MAP_HASSEMAPHORE", 0x200),
    ("MAP_NOCACHE", 0x400),
    ("MAP_JIT", 0x800),
    ("MAP_RESILIENT_CODESIGN", 0x2000),
    ("MAP_RESILIENT_MEDIA", 0x4000),
    ("MAP_32BIT", 0x8000),
    ("MAP_TRANSLATED_ALLOW_EXECUTE", 0x20000),
    ("MAP_UNIX03", 0x40000),
    ("MAP_TPRO", 0x80000),
    ("MADV_NORMAL", 0),
    ("MADV_RANDOM", 1),
    ("MADV_SEQUENTIAL", 2),
    ("MADV_WILLNEED", 3),
    ("MADV_DONTNEED", 4),
    ("MADV_FREE", 5),
    ("MADV_FREE_REUSABLE", 7),
    ("MADV_FREE_REUSE", 8),
];

/// The platform's `PROT_*`, `MAP_*` and `MADV_*` names, as CPython 3.15 exports them.
#[cfg(target_os = "linux")]
const CONSTANTS: &[(&str, i64)] = &[
    ("PROT_EXEC", libc::PROT_EXEC as i64),
    ("PROT_READ", libc::PROT_READ as i64),
    ("PROT_WRITE", libc::PROT_WRITE as i64),
    ("MAP_SHARED", libc::MAP_SHARED as i64),
    ("MAP_PRIVATE", libc::MAP_PRIVATE as i64),
    ("MAP_DENYWRITE", libc::MAP_DENYWRITE as i64),
    ("MAP_EXECUTABLE", libc::MAP_EXECUTABLE as i64),
    ("MAP_ANON", libc::MAP_ANON as i64),
    ("MAP_ANONYMOUS", libc::MAP_ANONYMOUS as i64),
    ("MAP_POPULATE", libc::MAP_POPULATE as i64),
    ("MAP_STACK", libc::MAP_STACK as i64),
    ("MAP_NORESERVE", libc::MAP_NORESERVE as i64),
    ("MADV_NORMAL", libc::MADV_NORMAL as i64),
    ("MADV_RANDOM", libc::MADV_RANDOM as i64),
    ("MADV_SEQUENTIAL", libc::MADV_SEQUENTIAL as i64),
    ("MADV_WILLNEED", libc::MADV_WILLNEED as i64),
    ("MADV_DONTNEED", libc::MADV_DONTNEED as i64),
    ("MADV_REMOVE", libc::MADV_REMOVE as i64),
    ("MADV_DONTFORK", libc::MADV_DONTFORK as i64),
    ("MADV_DOFORK", libc::MADV_DOFORK as i64),
    ("MADV_HWPOISON", libc::MADV_HWPOISON as i64),
    ("MADV_MERGEABLE", libc::MADV_MERGEABLE as i64),
    ("MADV_UNMERGEABLE", libc::MADV_UNMERGEABLE as i64),
    ("MADV_SOFT_OFFLINE", libc::MADV_SOFT_OFFLINE as i64),
    ("MADV_HUGEPAGE", libc::MADV_HUGEPAGE as i64),
    ("MADV_NOHUGEPAGE", libc::MADV_NOHUGEPAGE as i64),
    ("MADV_DONTDUMP", libc::MADV_DONTDUMP as i64),
    ("MADV_DODUMP", libc::MADV_DODUMP as i64),
    ("MADV_FREE", libc::MADV_FREE as i64),
];

/// Names only some architectures have.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const ARCH_CONSTANTS: &[(&str, i64)] = &[("MAP_32BIT", libc::MAP_32BIT as i64)];

/// Names only some architectures have.
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
const ARCH_CONSTANTS: &[(&str, i64)] = &[];

fn install(vm: &mut VmThread) -> PyResult<(Gc<Type>, Gc<Type>)> {
    if let (Some(mmap), Some(items)) = (vm.registered_type(&MMAP), vm.registered_type(&MMAP_ITEMS))
    {
        return Ok((mmap, items));
    }
    let mmap = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "mmap",
            module: "mmap",
            doc: Some(DOC),
            layout: native::layout(0),
            flags: TypeFlags::BASE_TYPE.union(TypeFlags::SUPPORTS_WEAKREF),
            methods: METHODS,
        },
        &[],
    )?;
    mmap.buffer.set(Some(&BUFFER_PROCS));
    vm.register_type(&MMAP, mmap);
    let items = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "_items",
            module: "mmap",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::NONE,
            methods: ITEM_METHODS,
        },
        &[],
    )?;
    vm.register_type(&MMAP_ITEMS, items);
    Ok((mmap, items))
}

/// Creates the native `mmap` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let (mmap, _) = install(vm)?;
    let module = crate::module::new(vm, "mmap")?;
    let value = mmap.value(&vm.rt);
    crate::module::add(vm, module, "mmap", value)?;
    let error = vm.rt.ty(BuiltinType::OSError).value(&vm.rt);
    crate::module::add(vm, module, "error", error)?;
    // SAFETY: `sysconf` has no memory-safety preconditions.
    let page = i64::from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as i32);
    for (name, number) in [
        ("PAGESIZE", page),
        ("ALLOCATIONGRANULARITY", page),
        ("ACCESS_DEFAULT", 0),
        ("ACCESS_READ", 1),
        ("ACCESS_WRITE", 2),
        ("ACCESS_COPY", 3),
        ("MS_ASYNC", i64::from(libc::MS_ASYNC)),
        ("MS_INVALIDATE", i64::from(libc::MS_INVALIDATE)),
        ("MS_SYNC", i64::from(libc::MS_SYNC)),
    ] {
        crate::module::add(
            vm,
            module,
            name,
            Value::int(number).expect("small constant"),
        )?;
    }
    for &(name, number) in CONSTANTS.iter().chain(ARCH_CONSTANTS) {
        crate::module::add(
            vm,
            module,
            name,
            Value::int(number).expect("small constant"),
        )?;
    }
    Ok(module)
}
