//! `node:fs`'s callback and promise functions as natives, for the operations whose result is
//! one `internal:fs` job: `stat`, `lstat`, `fstat`, `access`, `open`, `close`, `mkdir`
//! (recursive too, as one job), `mkdtemp`, `realpath` (and `.native`), `readlink`, `rename`,
//! `copyFile`, `link`, `symlink`, `unlink`, `chmod`, `chown`, `lchown`, `truncate`, `utimes`
//! and `lutimes`.
//!
//! Each converts its arguments at once, as the synchronous form does: an invalid argument
//! throws from the callback form and rejects the promise form. Then it submits the job
//! ([`fs_native::submit_node`]); its completion settles the promise, or calls the callback
//! from a later tick, with Node's error (`uvException`) or the shaped result.
//!
//! Every function has two definitions: `name` takes the callback last (validated as Node's
//! `cb`), `namePromise` returns the promise.

use abi::Value;
use objects::string::{self, Str};
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt};

use super::super::{is_nullish, str_is, throw, validate};
use super::sync::{args_helper, flag_bits, int32_in, mode_of, option, owner_of, path_encoding, readdir_request, rm_options, rmdir_options, small, statfs_request, time_of, two_paths};
use super::{Shape, descriptor_arg, path_named};
use crate::js_runtime::fs_native::{self, NodeFinish};
use crate::js_runtime::{arg, is_callable, name, vm_of};
use crate::state::VmThread;

/// The body of an operation: its arguments without the callback, and the callback
/// (`undefined` for the promise form).
pub(super) type Body = fn(&mut Rt, &[Value], Value) -> PyResult<Value>;

/// Defines the callback and promise natives of each operation body.
macro_rules! forms {
    ($($body:ident: $callback:ident, $promise:ident;)*) => {
        $(
            fn $callback(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
                callback_form(rt, args, $body)
            }
            fn $promise(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
                promise_form(rt, args, $body)
            }
        )*
    };
}

forms! {
    stat: stat_callback, stat_promise;
    lstat: lstat_callback, lstat_promise;
    fstat: fstat_callback, fstat_promise;
    access: access_callback, access_promise;
    open: open_callback, open_promise;
    close: close_callback, close_promise;
    mkdir: mkdir_callback, mkdir_promise;
    mkdtemp: mkdtemp_callback, mkdtemp_promise;
    realpath: realpath_callback, realpath_promise;
    realpath_native: realpath_native_callback, realpath_native_promise;
    readlink: readlink_callback, readlink_promise;
    rename: rename_callback, rename_promise;
    copy_file: copy_file_callback, copy_file_promise;
    link: link_callback, link_promise;
    symlink: symlink_callback, symlink_promise;
    unlink: unlink_callback, unlink_promise;
    chmod: chmod_callback, chmod_promise;
    chown: chown_callback, chown_promise;
    lchown: lchown_callback, lchown_promise;
    truncate: truncate_callback, truncate_promise;
    utimes: utimes_callback, utimes_promise;
    lutimes: lutimes_callback, lutimes_promise;
    readdir: readdir_callback, readdir_promise;
    rm: rm_callback, rm_promise;
    rmdir: rmdir_callback, rmdir_promise;
    futimes: futimes_callback, futimes_promise;
    statfs: statfs_callback, statfs_promise;
}

/// A native taking any number of arguments (a callback form takes its callback last).
const fn callback_def(js: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(js, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

static FUNCTIONS: &[MethodDef] = &[
    callback_def("stat", stat_callback),
    callback_def("statPromise", stat_promise),
    callback_def("lstat", lstat_callback),
    callback_def("lstatPromise", lstat_promise),
    callback_def("fstat", fstat_callback),
    callback_def("fstatPromise", fstat_promise),
    callback_def("access", access_callback),
    callback_def("accessPromise", access_promise),
    callback_def("open", open_callback),
    callback_def("openPromise", open_promise),
    callback_def("close", close_callback),
    callback_def("closePromise", close_promise),
    callback_def("mkdir", mkdir_callback),
    callback_def("mkdirPromise", mkdir_promise),
    callback_def("mkdtemp", mkdtemp_callback),
    callback_def("mkdtempPromise", mkdtemp_promise),
    callback_def("realpath", realpath_callback),
    callback_def("realpathPromise", realpath_promise),
    callback_def("realpathNative", realpath_native_callback),
    callback_def("realpathNativePromise", realpath_native_promise),
    callback_def("readlink", readlink_callback),
    callback_def("readlinkPromise", readlink_promise),
    callback_def("rename", rename_callback),
    callback_def("renamePromise", rename_promise),
    callback_def("copyFile", copy_file_callback),
    callback_def("copyFilePromise", copy_file_promise),
    callback_def("link", link_callback),
    callback_def("linkPromise", link_promise),
    callback_def("symlink", symlink_callback),
    callback_def("symlinkPromise", symlink_promise),
    callback_def("unlink", unlink_callback),
    callback_def("unlinkPromise", unlink_promise),
    callback_def("chmod", chmod_callback),
    callback_def("chmodPromise", chmod_promise),
    callback_def("chown", chown_callback),
    callback_def("chownPromise", chown_promise),
    callback_def("lchown", lchown_callback),
    callback_def("lchownPromise", lchown_promise),
    callback_def("truncate", truncate_callback),
    callback_def("truncatePromise", truncate_promise),
    callback_def("utimes", utimes_callback),
    callback_def("utimesPromise", utimes_promise),
    callback_def("lutimes", lutimes_callback),
    callback_def("lutimesPromise", lutimes_promise),
    callback_def("readdir", readdir_callback),
    callback_def("readdirPromise", readdir_promise),
    callback_def("rm", rm_callback),
    callback_def("rmPromise", rm_promise),
    callback_def("rmdir", rmdir_callback),
    callback_def("rmdirPromise", rmdir_promise),
    callback_def("futimes", futimes_callback),
    callback_def("futimesPromise", futimes_promise),
    callback_def("statfs", statfs_callback),
    callback_def("statfsPromise", statfs_promise),
    callback_def("openFileHandlePromise", open_file_handle_promise),
];

/// Adds the functions to `internal:node/fs`.
pub(super) fn export(vm: &mut VmThread, module: Value) -> PyResult<()> {
    super::super::export_functions(&mut vm.rt, module, FUNCTIONS)
}

/// The callback form: the last argument is the callback (`validateFunction(cb, "cb")`), the
/// others go to `body`, whose argument errors throw.
pub(super) fn callback_form(rt: &mut Rt, args: &[Value], body: Body) -> PyResult<Value> {
    let (callback, rest) = match args.split_last() {
        Some((&callback, rest)) => (callback, rest),
        None => (Value::UNDEFINED, args),
    };
    if !is_callable(rt, callback) {
        let label = name(rt, "cb")?;
        validate(rt, "validateFunction", &[callback, label])?;
    }
    body(rt, rest, callback).map(|_| Value::UNDEFINED)
}

/// The promise form: `body`'s promise, or a promise rejected with what its argument checks
/// threw.
pub(super) fn promise_form(rt: &mut Rt, args: &[Value], body: Body) -> PyResult<Value> {
    match body(rt, args, Value::UNDEFINED) {
        Ok(promise) => Ok(promise),
        Err(_) => {
            let reason = super::super::caught(rt)?;
            abi::rooted(rt, 2, |rt, roots| {
                roots.set(0, reason);
                let promise = crate::js_runtime::promise::new_promise(vm_of(rt))?;
                roots.set(1, promise);
                crate::js_runtime::promise::reject(vm_of(rt), roots[1], roots[0])?;
                Ok(roots[1])
            })
        }
    }
}

/// Submits `op` with `args` (path and destination as Node's error names them).
pub(super) fn submit(rt: &mut Rt, op: &'static str, args: &[Value], finish: NodeFinish, callback: Value) -> PyResult<Value> {
    abi::rooted(rt, args.len() + 1, |rt, roots| {
        roots.copy_from_slice(1, args);
        let op = name(rt, op)?;
        roots.set(0, op);
        let all: Vec<Value> = (0..=args.len()).map(|index| roots[index]).collect();
        fs_native::submit_node(rt, &all, finish, callback)
    })
}

/// A finish naming `syscall`, `path` and `dest`, shaping the result as `shape`.
pub(super) const fn finish(syscall: &'static str, path: Value, dest: Value, shape: Shape) -> NodeFinish {
    NodeFinish { syscall, path, dest, shape, handle: Value::UNDEFINED }
}

/// `options.bigint`, validated as a boolean when given.
fn bigint_option(rt: &mut Rt, options: Value) -> PyResult<bool> {
    let value = option(rt, options, "bigint")?;
    if value.is_undefined() {
        return Ok(false);
    }
    if !value.is_bool() {
        let label = name(rt, "options.bigint")?;
        validate(rt, "validateBoolean", &[value, label])?;
    }
    Ok(value.as_bool())
}

fn stat(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    stat_path(rt, args, callback, "stat", true)
}

fn lstat(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    stat_path(rt, args, callback, "lstat", false)
}

/// `stat`/`lstat(path, options)`: a `Stats` (`BigIntStats` with `bigint`); with
/// `throwIfNoEntry: false`, a missing entry is `undefined`.
fn stat_path(rt: &mut Rt, args: &[Value], callback: Value, syscall: &'static str, follow: bool) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, file);
        let options = arg(args, 1);
        let bigint = bigint_option(rt, options)?;
        let required = option(rt, options, "throwIfNoEntry")?;
        if !required.is_undefined() && !required.is_bool() {
            let label = name(rt, "options.throwIfNoEntry")?;
            validate(rt, "validateBoolean", &[required, label])?;
        }
        let quiet = required == Value::FALSE;
        let shape = Shape::Stats { bigint, quiet };
        submit(rt, "stat", &[roots[0], Value::from_bool(follow)], finish(syscall, roots[0], Value::UNDEFINED, shape), callback)
    })
}

/// `fstat(fd, options)`.
fn fstat(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    let fd = descriptor_arg(rt, arg(args, 0))?;
    let bigint = bigint_option(rt, arg(args, 1))?;
    let shape = Shape::Stats { bigint, quiet: false };
    submit(rt, "stat", &[small(fd.into()), Value::TRUE], finish("fstat", Value::UNDEFINED, Value::UNDEFINED, shape), callback)
}

/// `access(path, mode = F_OK)`.
fn access(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, file);
        let mode = arg(args, 1);
        let mode = if is_nullish(mode) { 0 } else { int32_in(rt, mode, "mode", 0, 7)? };
        submit(rt, "access", &[roots[0], small(mode.into())], finish("access", roots[0], Value::UNDEFINED, Shape::Unit), callback)
    })
}

/// `fsPromises.open(path, flags = "r", mode = 0o666)`: a `FileHandle`.
fn open_file_handle_promise(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    promise_form(rt, args, |rt, args, callback| opened(rt, args, callback, "openHandle", Shape::Handle))
}

/// `open(path, flags = "r", mode = 0o666)`: the descriptor.
fn open(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    opened(rt, args, callback, "open", Shape::Value)
}

/// An `open` job (`op`) of `path`, `flags` and `mode`, its descriptor shaped as `shape`.
fn opened(rt: &mut Rt, args: &[Value], callback: Value, op: &'static str, shape: Shape) -> PyResult<Value> {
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
        let mode = if is_nullish(mode) { small(0o666) } else { mode_of(rt, mode)? };
        roots.set(2, mode);
        submit(rt, op, &[roots[0], roots[1], roots[2]], finish("open", roots[0], Value::UNDEFINED, shape), callback)
    })
}

/// `close(fd)`.
fn close(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    let fd = descriptor_arg(rt, arg(args, 0))?;
    submit(rt, "close", &[small(fd.into())], finish("close", Value::UNDEFINED, Value::UNDEFINED, Shape::Unit), callback)
}

/// `mkdir(path, options)`: `undefined`, or with `recursive` the first directory it made.
fn mkdir(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    let (recursive, mode) = super::sync::mkdir_options(rt, arg(args, 1))?;
    let dir = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, dir);
        let (op, shape) = if recursive { ("mkdirp", Shape::Value) } else { ("mkdir", Shape::Unit) };
        submit(rt, op, &[roots[0], mode], finish("mkdir", roots[0], Value::UNDEFINED, shape), callback)
    })
}

/// `mkdtemp(prefix, options)`: libuv's `mkdtemp` of `prefix` followed by `XXXXXX`.
fn mkdtemp(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    let prefix = path_named(rt, arg(args, 0), "prefix")?;
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, prefix);
        let encoding = path_encoding(rt, arg(args, 1))?.unwrap_or(Value::UNDEFINED);
        roots.set(1, encoding);
        let suffix = name(rt, "XXXXXX")?;
        let template = string::concat(
            rt,
            Gc::<Str>::downcast(roots[0]).expect("a path is a string"),
            Gc::<Str>::exact(suffix).expect("interned string"),
        )?;
        roots.set(2, template);
        submit(rt, "mkdtemp", &[roots[2]], finish("mkdtemp", roots[2], Value::UNDEFINED, Shape::Encoded(roots[1])), callback)
    })
}

/// `realpath(path, options)`: `..` folds before links are followed.
fn realpath(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    resolve(rt, args, callback, "realpathResolved", "lstat")
}

/// `realpath.native(path, options)`.
fn realpath_native(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    resolve(rt, args, callback, "realpath", "realpath")
}

fn resolve(rt: &mut Rt, args: &[Value], callback: Value, op: &'static str, syscall: &'static str) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, file);
        let encoding = path_encoding(rt, arg(args, 1))?.unwrap_or(Value::UNDEFINED);
        roots.set(1, encoding);
        // Node's message names an empty path as no path.
        let shown = if Gc::<Str>::exact(roots[0]).is_some_and(|text| string::len(text) == 0) {
            Value::UNDEFINED
        } else {
            roots[0]
        };
        submit(rt, op, &[roots[0]], finish(syscall, shown, Value::UNDEFINED, Shape::Encoded(roots[1])), callback)
    })
}

/// `readlink(path, options)`: the link's text in `encoding`.
fn readlink(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, file);
        let encoding = path_encoding(rt, arg(args, 1))?.unwrap_or(Value::UNDEFINED);
        roots.set(1, encoding);
        submit(rt, "readlink", &[roots[0]], finish("readlink", roots[0], Value::UNDEFINED, Shape::Decoded(roots[1])), callback)
    })
}

/// `rename(oldPath, newPath)`.
fn rename(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    let (from, to) = two_paths(rt, args, "oldPath", "newPath")?;
    submit(rt, "rename", &[from, to], finish("rename", from, to, Shape::Unit), callback)
}

/// `copyFile(src, dest, mode = 0)`.
fn copy_file(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    let (from, to) = two_paths(rt, args, "src", "dest")?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, from);
        roots.set(1, to);
        let mode = arg(args, 2);
        let mode = if is_nullish(mode) { 0 } else { int32_in(rt, mode, "mode", 0, 7)? };
        submit(rt, "copyFile", &[roots[0], roots[1], small(mode.into())], finish("copyfile", roots[0], roots[1], Shape::Unit), callback)
    })
}

/// `link(existingPath, newPath)`.
fn link(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    let (from, to) = two_paths(rt, args, "existingPath", "newPath")?;
    submit(rt, "link", &[from, to], finish("link", from, to, Shape::Unit), callback)
}

/// `symlink(target, path, type)`.
fn symlink(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    let (source, dest) = two_paths(rt, args, "target", "path")?;
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, source);
        roots.set(1, dest);
        let kind = arg(args, 2);
        let flags = if is_nullish(kind) {
            -1
        } else if str_is(kind, "file") {
            0
        } else if str_is(kind, "dir") {
            1
        } else if str_is(kind, "junction") {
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
        submit(rt, "symlink", &[roots[2], roots[1], small(flags)], finish("symlink", roots[0], roots[1], Shape::Unit), callback)
    })
}

/// `unlink(path)`.
fn unlink(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    submit(rt, "unlink", &[file], finish("unlink", file, Value::UNDEFINED, Shape::Unit), callback)
}

/// `chmod(path, mode)`.
fn chmod(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, file);
        let mode = mode_of(rt, arg(args, 1))?;
        submit(rt, "chmod", &[roots[0], mode], finish("chmod", roots[0], Value::UNDEFINED, Shape::Unit), callback)
    })
}

fn chown(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    owner(rt, args, callback, "chown")
}

fn lchown(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    owner(rt, args, callback, "lchown")
}

/// `chown`/`lchown(path, uid, gid)`.
fn owner(rt: &mut Rt, args: &[Value], callback: Value, op: &'static str) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, file);
        let uid = owner_of(rt, arg(args, 1), "uid")?;
        let gid = owner_of(rt, arg(args, 2), "gid")?;
        submit(rt, op, &[roots[0], uid, gid], finish(op, roots[0], Value::UNDEFINED, Shape::Unit), callback)
    })
}

/// `truncate(path, len = 0)`: Node opens the file first, so a failure names `open`.
fn truncate(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, file);
        let len = arg(args, 1);
        let len = if len.is_undefined() {
            small(0)
        } else if len.is_int() {
            small(len.as_int().max(0))
        } else {
            super::super::call_export(rt, "internal:fs/metadata", "lengthOf", &[len])?
        };
        submit(rt, "truncate", &[roots[0], len], finish("open", roots[0], Value::UNDEFINED, Shape::Unit), callback)
    })
}

fn utimes(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    times(rt, args, callback, "utimes", "utime")
}

fn lutimes(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    times(rt, args, callback, "lutimes", "lutime")
}

/// `utimes`/`lutimes(path, atime, mtime)`.
fn times(rt: &mut Rt, args: &[Value], callback: Value, op: &'static str, syscall: &'static str) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, file);
        let atime = time_of(rt, arg(args, 1), "atime")?;
        roots.set(1, atime);
        let mtime = time_of(rt, arg(args, 2), "mtime")?;
        submit(rt, op, &[roots[0], roots[1], mtime], finish(syscall, roots[0], Value::UNDEFINED, Shape::Unit), callback)
    })
}

/// `readdir(path, options)`: one `readdir` job, or with `recursive` one `readTree` job.
fn readdir(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    let (op, dir, shape) = readdir_request(rt, args, !callback.is_undefined())?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, dir);
        let [kept, _] = shape.values();
        roots.set(1, kept);
        submit(rt, op, &[roots[0]], finish("scandir", roots[0], Value::UNDEFINED, shape), callback)
    })
}

/// `rm(path, options)`: one `remove` job (Node's `validateRmOptions` `lstat` and `rimraf`).
fn rm(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    let file = path_named(rt, arg(args, 0), "path")?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, file);
        let [recursive, force, retries, delay] = rm_options(rt, arg(args, 1))?;
        submit(rt, "remove", &[roots[0], recursive, force, retries, delay], finish("rm", roots[0], Value::UNDEFINED, Shape::Unit), callback)
    })
}

/// `rmdir(path, options)`.
fn rmdir(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    if callback.is_undefined() {
        // The promise form validates the path first.
        let dir = path_named(rt, arg(args, 0), "path")?;
        return abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, dir);
            rmdir_options(rt, arg(args, 1))?;
            submit(rt, "rmdir", &[roots[0]], finish("rmdir", roots[0], Value::UNDEFINED, Shape::Unit), callback)
        });
    }
    rmdir_options(rt, arg(args, 1))?;
    let dir = path_named(rt, arg(args, 0), "path")?;
    submit(rt, "rmdir", &[dir], finish("rmdir", dir, Value::UNDEFINED, Shape::Unit), callback)
}

/// `futimes(fd, atime, mtime)`.
fn futimes(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    abi::rooted(rt, 2, |rt, roots| {
        let atime = time_of(rt, arg(args, 1), "atime")?;
        roots.set(0, atime);
        let mtime = time_of(rt, arg(args, 2), "mtime")?;
        roots.set(1, mtime);
        let fd = descriptor_arg(rt, arg(args, 0))?;
        submit(rt, "futimes", &[small(fd.into()), roots[0], roots[1]], finish("futime", Value::UNDEFINED, Value::UNDEFINED, Shape::Unit), callback)
    })
}

/// `statfs(path, options)`: a `StatFs`.
fn statfs(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    let (dir, bigint) = statfs_request(rt, args)?;
    submit(rt, "statfs", &[dir, Value::from_bool(bigint)], finish("statfs", dir, Value::UNDEFINED, Shape::StatFs), callback)
}
