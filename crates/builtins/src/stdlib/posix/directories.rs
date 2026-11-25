//! Directory enumeration and GC-owned, lazily consumed native directory streams.
//! Path conversion and auditing precede opening or duplicating directory streams.

use super::*;
use crate::stdlib::release;
use core::cell::Cell;
use objects::{TypeFlags, instance, native, repr, typeops};
use vm::TypeKey;

/// Registry identity of `posix.DirEntry`.
pub static DIR_ENTRY: TypeKey = TypeKey::new("posix.DirEntry");
/// Registry identity of the resource-owning `posix.ScandirIterator`.
pub static SCANDIR_ITERATOR: TypeKey = TypeKey::new("posix.ScandirIterator");

struct Scandir {
    directory: Cell<*mut libc::DIR>,
    source_fd: i32,
    source: Value,
    prefix: Vec<u8>,
}

impl Scandir {
    fn close(&self) {
        let directory = self.directory.replace(core::ptr::null_mut());
        if !directory.is_null() {
            // SAFETY: this object exclusively owns directory and clears its pointer first.
            unsafe {
                if self.source_fd >= 0 {
                    libc::rewinddir(directory);
                }
                libc::closedir(directory);
            }
        }
    }
}

// SAFETY: source is the only GC edge. Drop closes only the privately owned C stream,
// without allocating, running Python, or touching any other GC object.
unsafe impl native::NativeObject for Scandir {
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.source);
    }

    fn external_bytes(&self) -> usize {
        self.prefix.capacity()
    }
}

impl Drop for Scandir {
    fn drop(&mut self) {
        self.close();
    }
}

fn scanner<'a>(rt: &mut Rt, value: &'a Value) -> PyResult<&'a Scandir> {
    native::get::<Scandir>(value)
        .ok_or_else(|| rt.raise(Exc::TypeError, "expected posix.ScandirIterator"))
}

/// Installs `DirEntry`, the private iterator type and the enumeration functions.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    let entry = if let Some(ty) = vm.registered_type(&DIR_ENTRY) {
        ty
    } else {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name: "DirEntry",
                module: "posix",
                doc: Some("An entry in a directory."),
                layout: instance::layout(7),
                flags: TypeFlags::NONE,
                methods: ENTRY_METHODS,
            },
            &[],
        )?;
        vm.register_type(&DIR_ENTRY, ty);
        ty
    };
    let iterator = if let Some(ty) = vm.registered_type(&SCANDIR_ITERATOR) {
        ty
    } else {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name: "ScandirIterator",
                module: "posix",
                doc: None,
                layout: native::layout(0),
                flags: TypeFlags::NONE,
                methods: ITERATOR_METHODS,
            },
            &[],
        )?;
        vm.register_type(&SCANDIR_ITERATOR, ty);
        ty
    };
    let value = entry.value(&vm.rt);
    crate::module::add(vm, module, "DirEntry", value)?;
    let _ = iterator;
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(())
}

fn open_directory(
    rt: &mut Rt,
    value: Value,
    function: &str,
    event: &str,
) -> PyResult<(*mut libc::DIR, Value, i32, Vec<u8>)> {
    let descriptor = if !is_path(rt, value) && has_index(rt, value) {
        Some(path_descriptor(rt, value)?)
    } else {
        None
    };
    let pathname = if descriptor.is_none() && !value.is_none() && !value.is_missing() {
        Some(path(rt, value, function, PathKind::Directory)?)
    } else {
        None
    };
    let audit_path = pathname
        .as_ref()
        .map_or_else(|| default(value, Value::NONE), |path| path.value);
    audit(rt, event, &[audit_path])?;
    if let Some(descriptor) = descriptor {
        // SAFETY: fcntl duplicates the descriptor and atomically marks it close-on-exec.
        let duplicate = unsafe { libc::fcntl(descriptor, libc::F_DUPFD_CLOEXEC, 0) };
        if duplicate < 0 {
            return Err(last_error(rt, Value::NONE, Value::NONE));
        }
        // SAFETY: duplicate is an owned descriptor; fdopendir takes ownership on success.
        let directory = unsafe { libc::fdopendir(duplicate) };
        if directory.is_null() {
            let errno = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            // SAFETY: failed fdopendir did not take ownership of the descriptor.
            unsafe {
                libc::close(duplicate);
            }
            // CPython's `path_error` names the descriptor argument.
            return Err(os_error(rt, errno, value, Value::NONE));
        }
        return Ok((directory, Value::NONE, descriptor, Vec::new()));
    }
    let value = if let Some(pathname) = pathname {
        pathname
    } else {
        let current = string::from_str(rt, ".")?;
        path(rt, current, function, PathKind::Directory)?
    };
    let resolved = resolve_at(rt, &value.c, libc::AT_FDCWD);
    let name: &CStr = resolved.as_ref();
    // CPython releases the GIL around `opendir`.
    let opened = release::released(rt, || {
        // SAFETY: name is a NUL-terminated C string.
        let directory = unsafe { libc::opendir(name.as_ptr()) };
        if directory.is_null() {
            Err(release::errno())
        } else {
            // SAFETY: the new stream holds no heap reference and only this call uses it.
            Ok(unsafe { release::Detached::new(directory) })
        }
    });
    let directory = match opened {
        Ok(directory) => directory.into_inner(),
        Err(errno) => return Err(os_error(rt, errno, value.value, Value::NONE)),
    };
    Ok((directory, value.value, -1, value.c.into_bytes()))
}

fn next_entry(directory: *mut libc::DIR) -> Result<Option<*mut libc::dirent>, i32> {
    loop {
        descriptors::clear_errno();
        // SAFETY: caller owns a live directory stream and performs no concurrent readdir.
        let entry = unsafe { libc::readdir(directory) };
        if entry.is_null() {
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return if errno == 0 { Ok(None) } else { Err(errno) };
        }
        // SAFETY: readdir returned a valid entry whose d_name is NUL-terminated.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if name != b"." && name != b".." {
            return Ok(Some(entry));
        }
    }
}

fn listdir(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value] = bind(rt, "listdir", args, names, ["path"], 0, 1)?;
    let (directory, source, source_fd, _) = open_directory(rt, value, "listdir", "os.listdir")?;
    // SAFETY: open_directory transferred ownership of the stream here; nothing else uses it.
    let stream = unsafe { release::Detached::new(directory) };
    // CPython releases the GIL around each `readdir` and the final `closedir`; the names are
    // gathered into Rust memory (concatenated, each ending at the offset in `ends`) in one
    // release and decoded afterwards.
    let read = release::released(rt, || {
        let directory = stream.into_inner();
        let mut names = Vec::new();
        let mut ends = Vec::new();
        let outcome = loop {
            match next_entry(directory) {
                Ok(Some(entry)) => {
                    // SAFETY: readdir returned a valid entry whose d_name is NUL-terminated.
                    let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
                    names.extend_from_slice(name);
                    ends.push(names.len());
                }
                Ok(None) => break Ok(()),
                Err(errno) => break Err(errno),
            }
        };
        // SAFETY: this closure owns the stream and closes it exactly once.
        unsafe {
            if source_fd >= 0 {
                libc::rewinddir(directory);
            }
            libc::closedir(directory);
        }
        outcome.map(|()| (names, ends))
    });
    let (names, ends) = read.map_err(|errno| os_error(rt, errno, source, Value::NONE))?;
    let output = list::from_slice(rt, &[])?;
    let list = Gc::<list::List>::exact(output).expect("list");
    let as_bytes = Gc::<bytes::Bytes>::downcast(source).is_some();
    let mut start = 0;
    for end in ends {
        let name = &names[start..end];
        start = end;
        let name = if as_bytes {
            bytes::from_bytes(rt, name)?
        } else {
            decode_path(rt, name)?
        };
        list::append(rt, list, name)?;
    }
    Ok(output)
}

fn scandir(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value] = bind(rt, "scandir", args, names, ["path"], 0, 1)?;
    // SAFETY: every native module call belongs to a VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm
        .registered_type(&SCANDIR_ITERATOR)
        .expect("scandir installed");
    let (directory, source, source_fd, prefix) =
        open_directory(&mut vm.rt, value, "scandir", "os.scandir")?;
    native::alloc(
        &mut vm.rt,
        ty,
        Scandir {
            directory: Cell::new(directory),
            source_fd,
            source,
            prefix,
        },
    )
}

fn iterator_self(rt: &mut Rt, this: Value) -> PyResult<Value> {
    scanner(rt, &this)?;
    Ok(this)
}

fn iterator_close(rt: &mut Rt, this: Value) -> PyResult<Value> {
    scanner(rt, &this)?.close();
    Ok(Value::NONE)
}

fn iterator_finalize(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let scanner = scanner(rt, &this)?;
    if scanner.directory.get().is_null() {
        return Ok(Value::NONE);
    }
    // Release the descriptor before any Python operation, including repr and warnings.
    scanner.close();
    let representation = repr::repr(rt, this)?;
    let representation = Gc::<string::Str>::downcast(representation).expect("repr str");
    let message = format!("unclosed scandir iterator {}", *representation);
    // SAFETY: this Python native method is invoked with its owning VmThread's Rt.
    let vm = unsafe { VmThread::from_rt(rt) };
    let category = vm
        .rt
        .ty(objects::BuiltinType::ResourceWarning)
        .value(&vm.rt);
    if crate::stdlib::warnings::warn_with_source(vm, category, &message, 1, this).is_err() {
        let errmsg = format!(
            "Exception ignored while finalizing scandir iterator {}",
            *representation
        );
        vm.rt.report_pending_unraisable(Value::NONE, &errmsg);
    }
    Ok(Value::NONE)
}

fn iterator_exit(rt: &mut Rt, this: Value, _args: &[Value]) -> PyResult<Value> {
    iterator_close(rt, this)
}

fn iterator_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let mut roots = abi::RootRange::new(&raw const this, 1);
    // SAFETY: this and roots stay at fixed addresses until the matching unlink.
    unsafe { rt.thread_mut().link_roots(&raw mut roots) };
    let result = iterator_next_rooted(rt, &this);
    // SAFETY: every success and failure path returns here after the linked range's use.
    unsafe { rt.thread_mut().unlink_roots(&raw mut roots) };
    result
}

fn iterator_next_rooted(rt: &mut Rt, this: &Value) -> PyResult<Value> {
    let scanner = scanner(rt, this)?;
    let directory = scanner.directory.get();
    if directory.is_null() {
        return Err(rt.raise(Exc::StopIteration, objects::ErrArg::Empty));
    }
    let entry = match next_entry(directory) {
        Ok(Some(entry)) => entry,
        Ok(None) => {
            scanner.close();
            return Err(rt.raise(Exc::StopIteration, objects::ErrArg::Empty));
        }
        Err(errno) => {
            scanner.close();
            return Err(os_error(rt, errno, scanner.source, Value::NONE));
        }
    };
    let result = make_entry(rt, scanner, entry);
    if result.is_err() {
        scanner.close();
    }
    result
}

const ENTRY_NAME: usize = 0;
const ENTRY_PATH: usize = 1;
const ENTRY_DTYPE: usize = 2;
const ENTRY_INODE: usize = 3;
const ENTRY_DIRECTORY: usize = 4;
const ENTRY_STAT: usize = 5;
const ENTRY_LSTAT: usize = 6;

fn field(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this).expect("DirEntry fields").get(index)
}

fn make_entry(rt: &mut Rt, scanner: &Scandir, entry: *mut libc::dirent) -> PyResult<Value> {
    // SAFETY: entry is the most recent readdir result and no subsequent readdir has occurred.
    let (name, inode, dtype) = unsafe {
        (
            CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes(),
            (*entry).d_ino,
            (*entry).d_type,
        )
    };
    let source = scanner.source;
    let source_fd = scanner.source_fd;
    let name_value = if Gc::<bytes::Bytes>::downcast(source).is_some() {
        bytes::from_bytes(rt, name)?
    } else {
        decode_path(rt, name)?
    };
    let path_value = if source_fd >= 0 {
        name_value
    } else {
        let separator = !scanner.prefix.is_empty() && scanner.prefix.last() != Some(&b'/');
        let mut joined =
            Vec::with_capacity(scanner.prefix.len() + usize::from(separator) + name.len());
        joined.extend_from_slice(&scanner.prefix);
        if separator {
            joined.push(b'/');
        }
        joined.extend_from_slice(name);
        if Gc::<bytes::Bytes>::downcast(source).is_some() {
            bytes::from_bytes(rt, &joined)?
        } else {
            decode_path(rt, &joined)?
        }
    };
    let inode = int::from_i128(rt, inode as i128)?;
    // SAFETY: native calls receive a VmThread runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm.registered_type(&DIR_ENTRY).expect("DirEntry installed");
    let value = instance::new(&mut vm.rt, ty)?;
    let fields = vm.rt.fields(value).expect("DirEntry fields");
    for (index, content) in [
        name_value,
        path_value,
        Value::int(i64::from(dtype)).expect("dtype"),
        inode,
        Value::int(i64::from(source_fd)).expect("descriptor"),
        Value::NONE,
        Value::NONE,
    ]
    .into_iter()
    .enumerate()
    {
        fields.set(&vm.rt, index, content);
    }
    Ok(value)
}

fn no_new(rt: &mut Rt, class: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let ty = Gc::<objects::Type>::downcast(class).expect("class");
    Err(rt.raise(
        Exc::TypeError,
        format!("cannot create '{}' instances", ty.display_name()),
    ))
}

fn entry_name(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, ENTRY_NAME))
}

fn entry_path(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, ENTRY_PATH))
}

fn entry_inode(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, ENTRY_INODE))
}

fn entry_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = field(rt, this, ENTRY_NAME);
    let name = repr::repr(rt, name)?;
    let name = Gc::<string::Str>::downcast(name).expect("repr str");
    string::from_str(rt, &format!("<DirEntry {}>", *name))
}

fn follow_argument(rt: &mut Rt, function: &str, args: &[Value], names: Value) -> PyResult<bool> {
    let [follow] = bind(rt, function, args, names, ["follow_symlinks"], 0, 0)?;
    number::truthy(rt, default(follow, Value::TRUE))
}

fn cached_stat(rt: &mut Rt, this: Value, follow: Value) -> PyResult<Value> {
    let follow = number::truthy(rt, follow)?;
    let dtype = field(rt, this, ENTRY_DTYPE).as_int() as u8;
    let lstat = field(rt, this, ENTRY_LSTAT);
    let existing = if follow {
        field(rt, this, ENTRY_STAT)
    } else {
        lstat
    };
    if !existing.is_none() {
        return Ok(existing);
    }
    let path = field(rt, this, ENTRY_PATH);
    let directory = field(rt, this, ENTRY_DIRECTORY);
    let directory = if directory.as_int() < 0 {
        Value::NONE
    } else {
        directory
    };
    if !follow || (dtype != libc::DT_LNK && dtype != libc::DT_UNKNOWN) {
        let result = if lstat.is_none() {
            records::stat_path(rt, path, directory, Value::FALSE)?
        } else {
            lstat
        };
        let fields = rt.fields(this).expect("DirEntry fields");
        fields.set(rt, ENTRY_LSTAT, result);
        if dtype != libc::DT_LNK && dtype != libc::DT_UNKNOWN {
            fields.set(rt, ENTRY_STAT, result);
        }
        return Ok(result);
    }
    if dtype == libc::DT_UNKNOWN {
        let result = cached_stat(rt, this, Value::FALSE)?;
        if stat_mode(rt, result)? & 0o170000 != 0o120000 {
            rt.fields(this)
                .expect("DirEntry fields")
                .set(rt, ENTRY_STAT, result);
            return Ok(result);
        }
    }
    let result = records::stat_path(rt, path, directory, Value::TRUE)?;
    rt.fields(this)
        .expect("DirEntry fields")
        .set(rt, ENTRY_STAT, result);
    Ok(result)
}

fn entry_stat(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let follow = follow_argument(rt, "stat", args, names)?;
    cached_stat(rt, this, boolean(follow))
}

fn stat_mode(rt: &mut Rt, stat: Value) -> PyResult<u32> {
    let name = intern::intern_static(rt, "st_mode")?;
    let mode = objects::attribute::getattr(rt, stat, name)?;
    Ok(integer(rt, mode)? as u32)
}

fn test_mode(rt: &mut Rt, this: Value, follow: Value, expected: u32) -> PyResult<Value> {
    let follow = number::truthy(rt, follow)?;
    let dtype = field(rt, this, ENTRY_DTYPE).as_int() as u8;
    if dtype != libc::DT_UNKNOWN && (!follow || dtype != libc::DT_LNK) {
        let actual = match dtype {
            libc::DT_DIR => 0o040000,
            libc::DT_REG => 0o100000,
            libc::DT_LNK => 0o120000,
            _ => 0,
        };
        return Ok(boolean(actual == expected));
    }
    let stat = match cached_stat(rt, this, boolean(follow)) {
        Ok(value) => value,
        Err(_) if rt.catch(Exc::FileNotFoundError) => return Ok(Value::FALSE),
        Err(error) => return Err(error),
    };
    Ok(boolean(stat_mode(rt, stat)? & 0o170000 == expected))
}

fn entry_is_dir(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let follow = follow_argument(rt, "is_dir", args, names)?;
    test_mode(rt, this, boolean(follow), 0o040000)
}

fn entry_is_file(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let follow = follow_argument(rt, "is_file", args, names)?;
    test_mode(rt, this, boolean(follow), 0o100000)
}

fn entry_is_symlink(rt: &mut Rt, this: Value) -> PyResult<Value> {
    test_mode(rt, this, Value::FALSE, 0o120000)
}

const fn entry_is_junction(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(Value::FALSE)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("listdir", NativeFn::Keywords(listdir)),
    MethodDef::method("scandir", NativeFn::Keywords(scandir)),
];
static ITERATOR_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(no_new)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(iterator_next)),
    MethodDef::method("__del__", NativeFn::NoArgs(iterator_finalize)),
    MethodDef::method("__enter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method(
        "__exit__",
        NativeFn::Positional {
            min: 3,
            max: 3,
            f: iterator_exit,
        },
    ),
    MethodDef::method("close", NativeFn::NoArgs(iterator_close)),
];
static ENTRY_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(no_new)),
    MethodDef::class_method(
        "__class_getitem__",
        NativeFn::OneArg(crate::generics::alias),
    ),
    MethodDef::getter("name", entry_name),
    MethodDef::getter("path", entry_path),
    MethodDef::method("__fspath__", NativeFn::NoArgs(entry_path)),
    MethodDef::method("__repr__", NativeFn::NoArgs(entry_repr)),
    MethodDef::method("inode", NativeFn::NoArgs(entry_inode)),
    MethodDef::method("stat", NativeFn::Keywords(entry_stat)),
    MethodDef::method("is_dir", NativeFn::Keywords(entry_is_dir)),
    MethodDef::method("is_file", NativeFn::Keywords(entry_is_file)),
    MethodDef::method("is_symlink", NativeFn::NoArgs(entry_is_symlink)),
    MethodDef::method("is_junction", NativeFn::NoArgs(entry_is_junction)),
];
