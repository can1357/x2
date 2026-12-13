//! `node:fs`'s synchronous path and descriptor functions as natives: `accessSync`,
//! `openSync`, `closeSync`, `mkdirSync`, `mkdtempSync`, `readdirSync`, `realpathSync` (and
//! `.native`), `readlinkSync`, `renameSync`, `copyFileSync`, `linkSync`, `symlinkSync`,
//! `unlinkSync`, `rmdirSync`, `rmSync`, `chmodSync`, `chownSync`, `lchownSync`,
//! `truncateSync`, `utimesSync`, `lutimesSync` and `futimesSync`.
//!
//! Each converts its arguments as Node's `lib/fs.js` does, runs the `internal:fs` operation
//! now (`fs_native::perform`) and throws `uvException` for the call that failed, naming the
//! syscall and paths Node names. Argument checks a native does not make itself (an option
//! that is not a number, a path that is not a plain string) go to the TS helpers Node's
//! messages come from: `internal:validators`, `internal:fs/metadata` and `internal:fs/args`.

use abi::Value;
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt, bytes, intern};

use super::super::{call_export, export_functions, get, is_nullish, node_error, throw, validate};
use super::{descriptor_arg, path_named, uv_error};
use crate::js_runtime::fs_native::{self, StatOf};
use crate::js_runtime::ops_helpers::{is_primitive, js_to_int32};
use crate::js_runtime::{arg, is_callable, name};
use crate::state::VmThread;

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("accessSync", NativeFn::Positional { min: 0, max: 2, f: access_sync }),
    MethodDef::method("openSync", NativeFn::Positional { min: 0, max: 3, f: open_sync }),
    MethodDef::method("closeSync", NativeFn::Positional { min: 0, max: 1, f: close_sync }),
    MethodDef::method("mkdirSync", NativeFn::Positional { min: 0, max: 2, f: mkdir_sync }),
    MethodDef::method("mkdtempSync", NativeFn::Positional { min: 0, max: 2, f: mkdtemp_sync }),
    MethodDef::method("readdirSync", NativeFn::Positional { min: 0, max: 2, f: readdir_sync }),
    MethodDef::method("realpathSync", NativeFn::Positional { min: 0, max: 2, f: realpath_sync }),
    MethodDef::method("realpathSyncNative", NativeFn::Positional { min: 0, max: 2, f: realpath_sync_native }),
    MethodDef::method("readlinkSync", NativeFn::Positional { min: 0, max: 2, f: readlink_sync }),
    MethodDef::method("renameSync", NativeFn::Positional { min: 0, max: 2, f: rename_sync }),
    MethodDef::method("copyFileSync", NativeFn::Positional { min: 0, max: 3, f: copy_file_sync }),
    MethodDef::method("linkSync", NativeFn::Positional { min: 0, max: 2, f: link_sync }),
    MethodDef::method("symlinkSync", NativeFn::Positional { min: 0, max: 3, f: symlink_sync }),
    MethodDef::method("unlinkSync", NativeFn::Positional { min: 0, max: 1, f: unlink_sync }),
    MethodDef::method("rmdirSync", NativeFn::Positional { min: 0, max: 2, f: rmdir_sync }),
    MethodDef::method("rmSync", NativeFn::Positional { min: 0, max: 2, f: rm_sync }),
    MethodDef::method("chmodSync", NativeFn::Positional { min: 0, max: 2, f: chmod_sync }),
    MethodDef::method("chownSync", NativeFn::Positional { min: 0, max: 3, f: chown_sync }),
    MethodDef::method("lchownSync", NativeFn::Positional { min: 0, max: 3, f: lchown_sync }),
    MethodDef::method("truncateSync", NativeFn::Positional { min: 0, max: 2, f: truncate_sync }),
    MethodDef::method("utimesSync", NativeFn::Positional { min: 0, max: 3, f: utimes_sync }),
    MethodDef::method("lutimesSync", NativeFn::Positional { min: 0, max: 3, f: lutimes_sync }),
    MethodDef::method("futimesSync", NativeFn::Positional { min: 0, max: 3, f: futimes_sync }),
    MethodDef::method("statfsSync", NativeFn::Positional { min: 0, max: 2, f: statfs_sync }),
];

/// Adds the functions to `internal:node/fs`.
pub(super) fn export(vm: &mut VmThread, module: Value) -> PyResult<()> {
    export_functions(&mut vm.rt, module, FUNCTIONS)
}

/// An immediate int.
pub(super) fn small(n: i64) -> Value {
    Value::int(n).expect("a small int")
}

/// Runs the `internal:fs` operation `op` with `args` now: its value, or Node's error for
/// `syscall` naming `path` and `dest` (`undefined` names neither).
fn run(rt: &mut Rt, op: &'static str, args: &[Value], syscall: &'static str, path: Value, dest: Value) -> PyResult<Value> {
    match run_raw(rt, op, args)? {
        Ok(value) => Ok(value),
        Err(error) => abi::rooted(rt, 2, |rt, roots| {
            roots.set(0, path);
            roots.set(1, dest);
            Err(uv_error(rt, error, syscall, roots[0], roots[1]))
        }),
    }
}

/// Runs the `internal:fs` operation `op` with `args` now: its value, or the system error.
fn run_raw(rt: &mut Rt, op: &'static str, args: &[Value]) -> PyResult<std::io::Result<Value>> {
    abi::rooted(rt, args.len() + 1, |rt, roots| {
        roots.copy_from_slice(1, args);
        let op = name(rt, op)?;
        roots.set(0, op);
        let all: Vec<Value> = (0..=args.len()).map(|index| roots[index]).collect();
        fs_native::perform(rt, &all)
    })
}

/// Calls the `internal:fs/args` helper `helper`.
pub(super) fn args_helper(rt: &mut Rt, helper: &'static str, args: &[Value]) -> PyResult<Value> {
    call_export(rt, "internal:fs/args", helper, args)
}

/// An int32 argument in `min..=max`, as `validateInt32(value, label, min, max)` checks it.
pub(super) fn int32_in(rt: &mut Rt, value: Value, label: &'static str, min: i32, max: i32) -> PyResult<i32> {
    if value.is_int() && (i64::from(min)..=i64::from(max)).contains(&value.as_int()) {
        return Ok(value.as_int() as i32);
    }
    let label = name(rt, label)?;
    validate(rt, "validateInt32", &[value, label, small(min.into()), small(max.into())])?;
    js_to_int32(rt, value)
}

/// A file mode argument: a uint32, or `internal:fs/metadata`'s `modeOf` (octal strings, Node's
/// errors).
pub(super) fn mode_of(rt: &mut Rt, mode: Value) -> PyResult<Value> {
    if mode.is_int() && (0..=i64::from(u32::MAX)).contains(&mode.as_int()) {
        return Ok(mode);
    }
    call_export(rt, "internal:fs/metadata", "modeOf", &[mode])
}

/// A user or group id: an integer in `-1..=0xffffffff` (`ownerId`).
pub(super) fn owner_of(rt: &mut Rt, id: Value, label: &'static str) -> PyResult<Value> {
    if id.is_int() && (-1..=i64::from(u32::MAX)).contains(&id.as_int()) {
        return Ok(id);
    }
    let label = name(rt, label)?;
    call_export(rt, "internal:fs/metadata", "ownerId", &[id, label])
}

/// A `utimes` time: a finite nonnegative number as it is, anything else through
/// `timestampOf` (negative means now; numeric strings; `Date`s).
pub(super) fn time_of(rt: &mut Rt, time: Value, label: &'static str) -> PyResult<Value> {
    if (time.is_int() && time.as_int() >= 0) || (time.is_float() && time.as_f64().is_finite() && time.as_f64() >= 0.0) {
        return Ok(time);
    }
    let label = name(rt, label)?;
    call_export(rt, "internal:fs/metadata", "timestampOf", &[time, label])
}

/// `options.<key>`, or `undefined` for nullish options.
pub(super) fn option(rt: &mut Rt, options: Value, key: &'static str) -> PyResult<Value> {
    if is_nullish(options) {
        return Ok(Value::UNDEFINED);
    }
    let key = name(rt, key)?;
    get(rt, options, key)
}

/// A boolean option (`undefined` reads `fallback`), as `validateBoolean(value, label)`.
pub(super) fn bool_option(rt: &mut Rt, options: Value, key: &'static str, label: &'static str, fallback: bool) -> PyResult<bool> {
    let value = option(rt, options, key)?;
    if value.is_undefined() {
        return Ok(fallback);
    }
    if !value.is_bool() {
        let label = name(rt, label)?;
        validate(rt, "validateBoolean", &[value, label])?;
    }
    Ok(value.as_bool())
}

/// A uint32 option (`undefined` reads `fallback`), as `validateUint32(value, label)`.
fn uint32_option(rt: &mut Rt, options: Value, key: &'static str, label: &'static str, fallback: u32) -> PyResult<u32> {
    let value = option(rt, options, key)?;
    if value.is_undefined() {
        return Ok(fallback);
    }
    if value.is_int() && (0..=i64::from(u32::MAX)).contains(&value.as_int()) {
        return Ok(value.as_int() as u32);
    }
    let label = name(rt, label)?;
    validate(rt, "validateUint32", &[value, label])?;
    Ok(js_to_int32(rt, value)? as u32)
}

/// Throws `ERR_INVALID_ARG_TYPE` for options that are neither a string nor an object.
pub(super) fn invalid_options(rt: &mut Rt, options: Value) -> objects::Raised {
    let made = (|| {
        let label = name(rt, "options")?;
        let string = name(rt, "string")?;
        let object = name(rt, "Object")?;
        let expected = list::from_slice(rt, &[string, object])?;
        node_error(rt, "invalidArgType", &[label, expected, options])
    })();
    match made {
        Ok(error) => throw(rt, error),
        Err(raised) => raised,
    }
}

/// The encoding a path result takes (`pathEncoding`), or `None` for UTF-8 (the default).
pub(super) fn path_encoding(rt: &mut Rt, options: Value) -> PyResult<Option<Value>> {
    if is_nullish(options) {
        return Ok(None);
    }
    let encoding = args_helper(rt, "pathEncoding", &[options])?;
    Ok((!is_utf8(encoding)).then_some(encoding))
}

/// Whether `encoding` is `"utf8"` or `"utf-8"`.
pub(super) fn is_utf8(encoding: Value) -> bool {
    Gc::<Str>::exact(encoding).is_some_and(|text| crate::js_runtime::str_is(text, "utf8") || crate::js_runtime::str_is(text, "utf-8"))
}

/// A path result in `encoding` (`None`: the string itself).
pub(super) fn encoded(rt: &mut Rt, path: Value, encoding: Option<Value>) -> PyResult<Value> {
    match encoding {
        None => Ok(path),
        Some(encoding) => args_helper(rt, "encodedPath", &[path, encoding]),
    }
}

/// `fs.accessSync(path, mode = F_OK)`.
fn access_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, file);
        let mode = arg(args, 1);
        let mode = if mode.is_undefined() { 0 } else { int32_in(rt, mode, "mode", 0, 7)? };
        run(rt, "access", &[roots[0], small(mode.into())], "access", roots[0], Value::UNDEFINED).map(|_| Value::UNDEFINED)
    })
}

/// `open(2)` flags of a flag string Node's `stringToFlags` knows.
#[cfg(unix)]
pub(super) fn flag_bits(flags: Value) -> Option<i32> {
    use libc::{O_APPEND, O_CREAT, O_EXCL, O_RDONLY, O_RDWR, O_SYNC, O_TRUNC, O_WRONLY};
    let text = Gc::<Str>::exact(flags)?;
    let units = string::narrow_units(&text)?;
    Some(match units {
        b"r" => O_RDONLY,
        b"rs" | b"sr" => O_RDONLY | O_SYNC,
        b"r+" => O_RDWR,
        b"rs+" | b"sr+" => O_RDWR | O_SYNC,
        b"w" => O_TRUNC | O_CREAT | O_WRONLY,
        b"wx" | b"xw" => O_TRUNC | O_CREAT | O_WRONLY | O_EXCL,
        b"w+" => O_TRUNC | O_CREAT | O_RDWR,
        b"wx+" | b"xw+" => O_TRUNC | O_CREAT | O_RDWR | O_EXCL,
        b"a" => O_APPEND | O_CREAT | O_WRONLY,
        b"ax" | b"xa" => O_APPEND | O_CREAT | O_WRONLY | O_EXCL,
        b"as" | b"sa" => O_APPEND | O_CREAT | O_WRONLY | O_SYNC,
        b"a+" => O_APPEND | O_CREAT | O_RDWR,
        b"ax+" | b"xa+" => O_APPEND | O_CREAT | O_RDWR | O_EXCL,
        b"as+" | b"sa+" => O_APPEND | O_CREAT | O_RDWR | O_SYNC,
        _ => return None,
    })
}

/// Every flag string goes through `flagsOf` where the C library's constants are not Python's.
#[cfg(windows)]
pub(super) fn flag_bits(_: Value) -> Option<i32> {
    None
}

/// `fs.openSync(path, flags = "r", mode = 0o666)`.
fn open_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, file);
        let flags = arg(args, 1);
        let flags = if is_nullish(flags) {
            small(i64::from(libc::O_RDONLY))
        } else if let Some(bits) = flag_bits(flags) {
            small(bits.into())
        } else if flags.is_int() {
            flags
        } else {
            let fallback = name(rt, "r")?;
            args_helper(rt, "flagsOf", &[flags, fallback])?
        };
        roots.set(1, flags);
        let mode = arg(args, 2);
        let mode = if mode.is_undefined() { small(0o666) } else { mode_of(rt, mode)? };
        roots.set(2, mode);
        run(rt, "open", &[roots[0], roots[1], roots[2]], "open", roots[0], Value::UNDEFINED)
    })
}

/// `fs.closeSync(fd)`.
fn close_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = descriptor_arg(rt, arg(args, 0))?;
    run(rt, "close", &[small(fd.into())], "close", Value::UNDEFINED, Value::UNDEFINED).map(|_| Value::UNDEFINED)
}

/// `mkdir`'s options (a mode, or `{ recursive, mode }`): whether recursive, and the mode
/// masked to its permission bits. Like Node, any other primitive reads as no options.
pub(super) fn mkdir_options(rt: &mut Rt, options: Value) -> PyResult<(bool, Value)> {
    let (recursive, mode) = if options.is_int() || options.is_float() || Gc::<Str>::exact(options).is_some() {
        (false, options)
    } else if is_primitive(options) {
        (false, Value::UNDEFINED)
    } else {
        let recursive = bool_option(rt, options, "recursive", "options.recursive", false)?;
        (recursive, option(rt, options, "mode")?)
    };
    let mode = if mode.is_undefined() { small(0o777) } else { mode_of(rt, mode)? };
    let bits = if mode.is_int() { mode.as_int() } else { i64::from(js_to_int32(rt, mode)?) };
    Ok((recursive, small(bits & 0o7777)))
}

/// `fs.mkdirSync(path, options)`: `undefined`, or with `recursive` the first directory it
/// created.
fn mkdir_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (recursive, mode) = mkdir_options(rt, arg(args, 1))?;
    let dir = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, dir);
        if recursive {
            return make_tree(rt, roots[0], mode);
        }
        run(rt, "mkdir", &[roots[0], mode], "mkdir", roots[0], Value::UNDEFINED).map(|_| Value::UNDEFINED)
    })
}

/// Creates `dir` and its missing parents: a missing parent is made before its child is tried
/// again, and an existing directory (another creator's) counts as made but not as ours.
fn make_tree(rt: &mut Rt, dir: Value, mode: Value) -> PyResult<Value> {
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, dir);
        let pending = list::from_slice(rt, &[dir])?;
        roots.set(1, pending);
        roots.set(2, Value::UNDEFINED);
        let pending = Gc::<List>::exact(pending).expect("fresh list");
        while let Some(target) = list::pop_dense(pending) {
            let made = abi::rooted(rt, 2, |rt, held| {
                held.set(0, target);
                match run_raw(rt, "mkdir", &[target, mode])? {
                    Ok(_) => {
                        if roots[2].is_undefined() {
                            roots.set(2, target);
                        }
                        Ok(None)
                    }
                    Err(error) if error.raw_os_error() == Some(libc::ENOENT) => {
                        let parent = call_export(rt, "node:path", "dirname", &[held[0]])?;
                        held.set(1, parent);
                        let empty = Gc::<Str>::exact(held[0]).is_some_and(|text| string::len(text) == 0);
                        if empty || string_eq(held[1], held[0]) {
                            return Ok(Some(error));
                        }
                        list::append(rt, pending, held[0])?;
                        list::append(rt, pending, held[1])?;
                        Ok(None)
                    }
                    Err(error) if error.raw_os_error() == Some(libc::EEXIST) => {
                        match fs_native::stat_now(rt, StatOf::Path { path: held[0], follow: true })? {
                            Ok(st) if st.mode as i32 & super::S_IFMT == super::S_IFDIR => Ok(None),
                            _ => Ok(Some(error)),
                        }
                    }
                    Err(error) => Ok(Some(error)),
                }
            })?;
            if let Some(error) = made {
                return Err(uv_error(rt, error, "mkdir", roots[0], Value::UNDEFINED));
            }
        }
        Ok(roots[2])
    })
}

/// Whether two strings hold the same text.
fn string_eq(left: Value, right: Value) -> bool {
    match (Gc::<Str>::exact(left), Gc::<Str>::exact(right)) {
        (Some(left), Some(right)) => string::code_points(left).eq(string::code_points(right)),
        _ => false,
    }
}

/// `fs.mkdtempSync(prefix, options)`: libuv's `mkdtemp` of `prefix` followed by `XXXXXX`.
fn mkdtemp_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let prefix = path_named(rt, arg(args, 0), "prefix")?;
    abi::rooted(rt, 4, |rt, roots| {
        roots.set(0, prefix);
        let encoding = path_encoding(rt, arg(args, 1))?;
        roots.set(1, encoding.unwrap_or(Value::UNDEFINED));
        let suffix = name(rt, "XXXXXX")?;
        let template = string::concat(
            rt,
            Gc::<Str>::downcast(roots[0]).expect("a path is a string"),
            Gc::<Str>::exact(suffix).expect("interned string"),
        )?;
        roots.set(2, template);
        let made = run(rt, "mkdtemp", &[roots[2]], "mkdtemp", roots[2], Value::UNDEFINED)?;
        roots.set(3, made);
        encoded(rt, roots[3], encoding.map(|_| roots[1]))
    })
}

/// `fs.realpathSync(path, options)`: `..` folds before links are followed.
fn realpath_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    realpath(rt, args, "realpathResolved", "lstat")
}

/// `fs.realpathSync.native(path, options)`: the operating system's `realpath`.
fn realpath_sync_native(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    realpath(rt, args, "realpath", "realpath")
}

fn realpath(rt: &mut Rt, args: &[Value], op: &'static str, syscall: &'static str) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, file);
        let encoding = path_encoding(rt, arg(args, 1))?;
        roots.set(1, encoding.unwrap_or(Value::UNDEFINED));
        // Node's message names an empty path as no path.
        let shown = if Gc::<Str>::exact(roots[0]).is_some_and(|text| string::len(text) == 0) {
            Value::UNDEFINED
        } else {
            roots[0]
        };
        let resolved = run(rt, op, &[roots[0]], syscall, shown, Value::UNDEFINED)?;
        roots.set(2, resolved);
        encoded(rt, roots[2], encoding.map(|_| roots[1]))
    })
}

/// `fs.readlinkSync(path, options)`: the link's text, decoded as `encoding` says.
fn readlink_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, file);
        let encoding = path_encoding(rt, arg(args, 1))?;
        roots.set(1, encoding.unwrap_or(Value::UNDEFINED));
        let target = run(rt, "readlink", &[roots[0]], "readlink", roots[0], Value::UNDEFINED)?;
        roots.set(2, target);
        if encoding.is_some() {
            return args_helper(rt, "decode", &[roots[2], roots[1]]);
        }
        let data = Gc::<bytes::Bytes>::downcast(roots[2]).expect("readlink yields bytes");
        let data = bytes::as_bytes(&data).to_vec();
        let replace = intern::intern_static(rt, "replace")?;
        bytes::decode(rt, &data, Value::MISSING, replace)
    })
}

/// Converts two path arguments named `first` and `second`, rooting the first while the
/// second converts.
pub(super) fn two_paths(rt: &mut Rt, args: &[Value], first: &'static str, second: &'static str) -> PyResult<(Value, Value)> {
    let from = path_named(rt, arg(args, 0), first)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, from);
        let to = path_named(rt, arg(args, 1), second)?;
        Ok((roots[0], to))
    })
}

/// `fs.renameSync(oldPath, newPath)`.
fn rename_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (from, to) = two_paths(rt, args, "oldPath", "newPath")?;
    run(rt, "rename", &[from, to], "rename", from, to).map(|_| Value::UNDEFINED)
}

/// `fs.copyFileSync(src, dest, mode = 0)`: libuv's copy with `COPYFILE_EXCL` and the clone flags.
fn copy_file_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (from, to) = two_paths(rt, args, "src", "dest")?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, from);
        roots.set(1, to);
        let mode = arg(args, 2);
        let mode = if mode.is_undefined() { 0 } else { int32_in(rt, mode, "mode", 0, 7)? };
        run(rt, "copyFile", &[roots[0], roots[1], small(mode.into())], "copyfile", roots[0], roots[1]).map(|_| Value::UNDEFINED)
    })
}

/// `fs.linkSync(existingPath, newPath)`.
fn link_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (from, to) = two_paths(rt, args, "existingPath", "newPath")?;
    run(rt, "link", &[from, to], "link", from, to).map(|_| Value::UNDEFINED)
}

/// `fs.symlinkSync(target, path, type)`: `type` is `"file"`, `"dir"` or `"junction"` (Windows),
/// or absent, when Windows inspects the target.
fn symlink_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (source, dest) = two_paths(rt, args, "target", "path")?;
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, source);
        roots.set(1, dest);
        let kind = arg(args, 2);
        let flags = if is_nullish(kind) {
            -1
        } else if super::super::str_is(kind, "file") {
            0
        } else if super::super::str_is(kind, "dir") {
            1
        } else if super::super::str_is(kind, "junction") {
            2
        } else {
            let error = args_helper(rt, "symlinkTypeError", &[kind])?;
            return Err(throw(rt, error));
        };
        // Windows link targets keep Windows separators.
        let link_target = if cfg!(windows) {
            let text = crate::js_runtime::rust_text(Gc::<Str>::downcast(roots[0]).expect("a path is a string"));
            crate::js_runtime::new_str(rt, &text.replace('/', "\\"))?
        } else {
            roots[0]
        };
        roots.set(2, link_target);
        run(rt, "symlink", &[roots[2], roots[1], small(flags)], "symlink", roots[0], roots[1]).map(|_| Value::UNDEFINED)
    })
}

/// `fs.unlinkSync(path)`.
fn unlink_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    run(rt, "unlink", &[file], "unlink", file, Value::UNDEFINED).map(|_| Value::UNDEFINED)
}

/// `fs.rmdirSync(path, options)`.
fn rmdir_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let dir = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, dir);
        rmdir_options(rt, arg(args, 1))?;
        run(rt, "rmdir", &[roots[0]], "rmdir", roots[0], Value::UNDEFINED).map(|_| Value::UNDEFINED)
    })
}

/// `rmdir`'s options: Node v26 refuses `recursive` (`ERR_INVALID_ARG_VALUE`, "is no longer
/// supported"), then `validateRmdirOptions` wants an object when given.
pub(super) fn rmdir_options(rt: &mut Rt, options: Value) -> PyResult<()> {
    if !is_nullish(options) {
        let recursive = option(rt, options, "recursive")?;
        if !recursive.is_undefined() {
            let label = name(rt, "options.recursive")?;
            let reason = name(rt, "is no longer supported")?;
            let error = node_error(rt, "invalidArgValue", &[label, recursive, reason])?;
            return Err(throw(rt, error));
        }
    }
    if !options.is_undefined() {
        let label = name(rt, "options")?;
        validate(rt, "validateObject", &[options, label])?;
    }
    Ok(())
}

/// `fs.rmSync(path, options)`: a file, or with `recursive` a directory tree (retried after
/// `EBUSY`, `EMFILE`, `ENFILE`, `ENOTEMPTY` and `EPERM` up to `maxRetries` times, waiting
/// `retryDelay` ms more each time); `force` ignores a missing path. One `remove` job.
fn rm_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let options = rm_options(rt, arg(args, 1))?;
    let file = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, file);
        let op = name(rt, "remove")?;
        roots.set(1, op);
        let [recursive, force, retries, delay] = options;
        let finish = super::forms::finish("rm", roots[0], Value::UNDEFINED, super::Shape::Unit);
        fs_native::perform_node(rt, &[roots[1], roots[0], recursive, force, retries, delay], &finish).map(|_| Value::UNDEFINED)
    })
}

/// `validateRmOptions`: `recursive`, `force` (booleans), `maxRetries` (a uint32) and
/// `retryDelay` (an int32 of at least 0), as the `remove` job takes them.
pub(super) fn rm_options(rt: &mut Rt, options: Value) -> PyResult<[Value; 4]> {
    if !options.is_undefined() {
        let label = name(rt, "options")?;
        validate(rt, "validateObject", &[options, label])?;
    }
    let force = bool_option(rt, options, "force", "options.force", false)?;
    let recursive = bool_option(rt, options, "recursive", "options.recursive", false)?;
    let delay = option(rt, options, "retryDelay")?;
    let delay = if delay.is_undefined() { 100 } else { int32_in(rt, delay, "options.retryDelay", 0, i32::MAX)? };
    let retries = uint32_option(rt, options, "maxRetries", "options.maxRetries", 0)?;
    Ok([Value::from_bool(recursive), Value::from_bool(force), small(retries.into()), small(delay.into())])
}

/// `fs.chmodSync(path, mode)`.
fn chmod_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, file);
        let mode = mode_of(rt, arg(args, 1))?;
        run(rt, "chmod", &[roots[0], mode], "chmod", roots[0], Value::UNDEFINED).map(|_| Value::UNDEFINED)
    })
}

/// `fs.chownSync(path, uid, gid)`.
fn chown_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    chown(rt, args, "chown")
}

/// `fs.lchownSync(path, uid, gid)`: the link itself.
fn lchown_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    chown(rt, args, "lchown")
}

fn chown(rt: &mut Rt, args: &[Value], op: &'static str) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, file);
        let uid = owner_of(rt, arg(args, 1), "uid")?;
        let gid = owner_of(rt, arg(args, 2), "gid")?;
        run(rt, op, &[roots[0], uid, gid], op, roots[0], Value::UNDEFINED).map(|_| Value::UNDEFINED)
    })
}

/// `fs.truncateSync(path, len = 0)`: Node opens the file first, so a failure names `open`.
fn truncate_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, file);
        let len = arg(args, 1);
        let len = if len.is_undefined() {
            small(0)
        } else if len.is_int() {
            small(len.as_int().max(0))
        } else {
            call_export(rt, "internal:fs/metadata", "lengthOf", &[len])?
        };
        run(rt, "truncate", &[roots[0], len], "open", roots[0], Value::UNDEFINED).map(|_| Value::UNDEFINED)
    })
}

/// `fs.utimesSync(path, atime, mtime)`.
fn utimes_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    times(rt, args, "utimes", "utime")
}

/// `fs.lutimesSync(path, atime, mtime)`: the link itself.
fn lutimes_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    times(rt, args, "lutimes", "lutime")
}

fn times(rt: &mut Rt, args: &[Value], op: &'static str, syscall: &'static str) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, file);
        let atime = time_of(rt, arg(args, 1), "atime")?;
        roots.set(1, atime);
        let mtime = time_of(rt, arg(args, 2), "mtime")?;
        run(rt, op, &[roots[0], roots[1], mtime], syscall, roots[0], Value::UNDEFINED).map(|_| Value::UNDEFINED)
    })
}

/// `fs.futimesSync(fd, atime, mtime)`.
fn futimes_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    abi::rooted(rt, 2, |rt, roots| {
        let atime = time_of(rt, arg(args, 1), "atime")?;
        roots.set(0, atime);
        let mtime = time_of(rt, arg(args, 2), "mtime")?;
        roots.set(1, mtime);
        let fd = descriptor_arg(rt, arg(args, 0))?;
        run(rt, "futimes", &[small(fd.into()), roots[0], roots[1]], "futime", Value::UNDEFINED, Value::UNDEFINED)
            .map(|_| Value::UNDEFINED)
    })
}

/// `readdir(path, options)`'s job: `readdir`, or `readTree` with `recursive`, of the
/// validated path, shaped as the encoding and `withFileTypes` say. With `strict` (the
/// synchronous and callback forms) `recursive` must be a boolean when given; the promise
/// form takes any truthy value.
pub(super) fn readdir_request(rt: &mut Rt, args: &[Value], strict: bool) -> PyResult<(&'static str, Value, super::Shape)> {
    let options = arg(args, 1);
    let (encoding, typed, recursive) = if is_nullish(options) || is_callable(rt, options) {
        (Value::UNDEFINED, false, Value::UNDEFINED)
    } else if Gc::<Str>::exact(options).is_some() {
        (options, false, Value::UNDEFINED)
    } else if is_primitive(options) {
        return Err(invalid_options(rt, options));
    } else {
        let encoding = option(rt, options, "encoding")?;
        let typed = crate::js_runtime::js_truthy(option(rt, options, "withFileTypes")?);
        let recursive = option(rt, options, "recursive")?;
        (encoding, typed, recursive)
    };
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, encoding);
        roots.set(1, recursive);
        if !super::super::str_is(roots[0], "buffer") && crate::js_runtime::js_truthy(roots[0]) && !is_utf8(roots[0]) {
            args_helper(rt, "assertEncoding", &[roots[0]])?;
        }
        let dir = path_named(rt, arg(args, 0), "path")?;
        let recursive = if !strict {
            crate::js_runtime::js_truthy(roots[1])
        } else if is_nullish(roots[1]) {
            false
        } else {
            if !roots[1].is_bool() {
                let label = name(rt, "options.recursive")?;
                validate(rt, "validateBoolean", &[roots[1], label])?;
            }
            roots[1].as_bool()
        };
        let encoding = if is_utf8(roots[0]) { Value::UNDEFINED } else { roots[0] };
        Ok((if recursive { "readTree" } else { "readdir" }, dir, super::Shape::Entries { encoding, typed }))
    })
}

/// `fs.readdirSync(path, options)`: the names (or `Buffer`s with `encoding: "buffer"`) in
/// sorted order; with `withFileTypes`, `Dirent`s; with `recursive`, the subdirectories'
/// entries after (and those of links to directories), breadth first, as paths relative to
/// `path`. One `readdir` or `readTree` job.
fn readdir_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (op, dir, shape) = readdir_request(rt, args, true)?;
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, dir);
        let [kept, _] = shape.values();
        roots.set(1, kept);
        let op = name(rt, op)?;
        roots.set(2, op);
        let finish = super::forms::finish("scandir", roots[0], Value::UNDEFINED, shape);
        fs_native::perform_node(rt, &[roots[2], roots[0]], &finish)
    })
}

/// `fs.statfsSync(path, options)`: a `StatFs` (of BigInts with `bigint: true`).
fn statfs_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (dir, bigint) = statfs_request(rt, args)?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, dir);
        let op = name(rt, "statfs")?;
        roots.set(1, op);
        let finish = super::forms::finish("statfs", roots[0], Value::UNDEFINED, super::Shape::StatFs);
        fs_native::perform_node(rt, &[roots[1], roots[0], Value::from_bool(bigint)], &finish)
    })
}

/// `statfs(path, options = { bigint: false })`: the validated path and `options.bigint ===
/// true` (Node reads it without validating it).
pub(super) fn statfs_request(rt: &mut Rt, args: &[Value]) -> PyResult<(Value, bool)> {
    let options = arg(args, 1);
    let bigint = if options.is_undefined() {
        false
    } else {
        let key = name(rt, "bigint")?;
        get(rt, options, key)? == Value::TRUE
    };
    let dir = path_named(rt, arg(args, 0), "path")?;
    Ok((dir, bigint))
}
