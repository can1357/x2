//! `node:fs`'s metadata classes and synchronous metadata functions as natives (ADR 0200).
//!
//! `Stats` and `BigIntStats` extend `StatsBase` (the fields and predicates both share) as in
//! Node's `lib/internal/fs/utils.js`, and `Dirent` is a directory entry. They are open classes:
//! instances are ordinary objects whose fields are own data properties in Node's order, and
//! the predicates read them back through the property protocol, so a changed `mode` counts.
//! The date accessors (`atime`, …) make a `Date` from the matching `*Ms` field on each read.
//!
//! `existsSync`, `statSync`, `lstatSync` and `fstatSync` run their system call directly
//! (`fs_native`) and build the `Stats` here; the other synchronous path functions are in
//! [`sync`]. A path that is not a plain string (a `Buffer`, a `URL`, text with a NUL) goes
//! through `internal:fs/args`' `toPath` for Node's conversion and errors, and a failed call
//! throws `internal:errors`' `uvException`. The TS module `node:fs` re-exports these, except
//! in a standalone executable, whose embedded files only the TS functions know.

mod forms;
mod handle;
mod io;
mod sync;

pub(in crate::js_runtime) use handle::{from_owner, transfer_owner, transferred};

use abi::Value;
use objects::{Gc, MethodDef, NativeFn, PyResult, Raised, Rt, int, string, string::Str};

use super::{Field, Key, call_export, export_functions, number};
use crate::binding::{This, native};
use crate::js_runtime::fs_native::{self, Stat, StatOf};
use crate::js_runtime::ops_helpers::{get_prop, js_to_int32};
use crate::js_runtime::{JS_OBJECT_PROTO_KEY, arg, bigint, construct, name, state_rt, type_error, type_rt, vm_of};
use crate::registry::StateKey;
use crate::state::VmThread;

const S_IFMT: i32 = 0o170_000;
const S_IFREG: i32 = 0o100_000;
const S_IFDIR: i32 = 0o040_000;
const S_IFCHR: i32 = 0o020_000;
const S_IFBLK: i32 = 0o060_000;
const S_IFIFO: i32 = 0o010_000;
const S_IFLNK: i32 = 0o120_000;
const S_IFSOCK: i32 = 0o140_000;

/// libuv's directory entry types (`fs.constants.UV_DIRENT_*`).
const UV_DIRENT_FILE: i64 = 1;
const UV_DIRENT_DIR: i64 = 2;
const UV_DIRENT_LINK: i64 = 3;
const UV_DIRENT_FIFO: i64 = 4;
const UV_DIRENT_SOCKET: i64 = 5;
const UV_DIRENT_CHAR: i64 = 6;
const UV_DIRENT_BLOCK: i64 = 7;

static DEV: Field = Field::new("dev");
static MODE: Field = Field::new("mode");
static NLINK: Field = Field::new("nlink");
static UID: Field = Field::new("uid");
static GID: Field = Field::new("gid");
static RDEV: Field = Field::new("rdev");
static BLKSIZE: Field = Field::new("blksize");
static INO: Field = Field::new("ino");
static SIZE: Field = Field::new("size");
static BLOCKS: Field = Field::new("blocks");
static ATIME_MS: Field = Field::new("atimeMs");
static MTIME_MS: Field = Field::new("mtimeMs");
static CTIME_MS: Field = Field::new("ctimeMs");
static BIRTHTIME_MS: Field = Field::new("birthtimeMs");
static ATIME_NS: Field = Field::new("atimeNs");
static MTIME_NS: Field = Field::new("mtimeNs");
static CTIME_NS: Field = Field::new("ctimeNs");
static BIRTHTIME_NS: Field = Field::new("birthtimeNs");
static NAME: Field = Field::new("name");
static PATH: Field = Field::new("path");
static PARENT_PATH: Field = Field::new("parentPath");
static TYPE: Key = Key::symbol("type");
static BIGINT: Key = Key::name("bigint");
static THROW_IF_NO_ENTRY: Key = Key::name("throwIfNoEntry");
static STATFS_TYPE: Field = Field::new("type");
static BSIZE: Field = Field::new("bsize");
static FRSIZE: Field = Field::new("frsize");
static FS_BLOCKS: Field = Field::new("blocks");
static BFREE: Field = Field::new("bfree");
static BAVAIL: Field = Field::new("bavail");
static FILES: Field = Field::new("files");
static FFREE: Field = Field::new("ffree");
static BYTES_READ: Key = Key::name("bytesRead");
static BUFFER: Key = Key::name("buffer");
static BUFFERS: Key = Key::name("buffers");
static TO_STRING: Key = Key::name("toString");
static BYTES_WRITTEN: Key = Key::name("bytesWritten");

/// `StatFs`'s fields, in the order its constructor sets them (and `internal:fs`'s `statfs`
/// result names them).
static STATFS_FIELDS: [&Field; 8] = [&STATFS_TYPE, &BSIZE, &FRSIZE, &FS_BLOCKS, &BFREE, &BAVAIL, &FILES, &FFREE];

/// `StatsBase`'s fields, in the order its constructor sets them.
static BASE_FIELDS: [&Field; 10] = [&DEV, &MODE, &NLINK, &UID, &GID, &RDEV, &BLKSIZE, &INO, &SIZE, &BLOCKS];
/// The millisecond times `Stats` and `BigIntStats` add, in order.
static MS_FIELDS: [&Field; 4] = [&ATIME_MS, &MTIME_MS, &CTIME_MS, &BIRTHTIME_MS];
/// The nanosecond times `BigIntStats` adds after them.
static NS_FIELDS: [&Field; 4] = [&ATIME_NS, &MTIME_NS, &CTIME_NS, &BIRTHTIME_NS];

/// Node's `StatsBase`: the ten integer fields and the file type predicates of `Stats` and
/// `BigIntStats`, and the date accessors over their `*Ms` fields.
pub(crate) struct StatsBase;

#[native(js, open, module = "fs", fields = ["dev", "mode", "nlink", "uid", "gid", "rdev", "blksize", "ino", "size", "blocks"])]
impl StatsBase {
    /// `StatsBase(dev, mode, nlink, uid, gid, rdev, blksize, ino, size, blocks)`.
    #[constructor]
    fn new(this: This, rt: &mut Rt, args: &[Value]) -> PyResult<()> {
        set_fields(rt, this.value(), &BASE_FIELDS, args, 0)
    }

    /// Whether `mode` names a regular file.
    fn is_file(this: This, rt: &mut Rt) -> PyResult<bool> {
        is_kind(rt, this.value(), S_IFREG)
    }

    /// Whether `mode` names a directory.
    fn is_directory(this: This, rt: &mut Rt) -> PyResult<bool> {
        is_kind(rt, this.value(), S_IFDIR)
    }

    /// Whether `mode` names a symbolic link.
    fn is_symbolic_link(this: This, rt: &mut Rt) -> PyResult<bool> {
        is_kind(rt, this.value(), S_IFLNK)
    }

    /// Whether `mode` names a FIFO.
    #[native(js = "isFIFO")]
    fn is_fifo(this: This, rt: &mut Rt) -> PyResult<bool> {
        is_kind(rt, this.value(), S_IFIFO)
    }

    /// Whether `mode` names a socket.
    fn is_socket(this: This, rt: &mut Rt) -> PyResult<bool> {
        is_kind(rt, this.value(), S_IFSOCK)
    }

    /// Whether `mode` names a character device.
    fn is_character_device(this: This, rt: &mut Rt) -> PyResult<bool> {
        is_kind(rt, this.value(), S_IFCHR)
    }

    /// Whether `mode` names a block device.
    fn is_block_device(this: This, rt: &mut Rt) -> PyResult<bool> {
        is_kind(rt, this.value(), S_IFBLK)
    }

    /// `new Date(Number(this.atimeMs))`.
    #[getter]
    fn atime(this: This, rt: &mut Rt) -> PyResult<Value> {
        date_of(rt, this.value(), &ATIME_MS)
    }

    /// `new Date(Number(this.mtimeMs))`.
    #[getter]
    fn mtime(this: This, rt: &mut Rt) -> PyResult<Value> {
        date_of(rt, this.value(), &MTIME_MS)
    }

    /// `new Date(Number(this.ctimeMs))`.
    #[getter]
    fn ctime(this: This, rt: &mut Rt) -> PyResult<Value> {
        date_of(rt, this.value(), &CTIME_MS)
    }

    /// `new Date(Number(this.birthtimeMs))`.
    #[getter]
    fn birthtime(this: This, rt: &mut Rt) -> PyResult<Value> {
        date_of(rt, this.value(), &BIRTHTIME_MS)
    }
}

/// Node's `fs.Stats`: numbers, with millisecond times.
pub(crate) struct Stats;

#[native(js, open, module = "fs", extends = StatsBase, fields = [
    "dev", "mode", "nlink", "uid", "gid", "rdev", "blksize", "ino", "size", "blocks",
    "atimeMs", "mtimeMs", "ctimeMs", "birthtimeMs",
])]
impl Stats {
    /// `new Stats(dev, mode, nlink, uid, gid, rdev, blksize, ino, size, blocks, atimeMs,
    /// mtimeMs, ctimeMs, birthtimeMs)`.
    #[constructor]
    fn new(this: This, rt: &mut Rt, args: &[Value]) -> PyResult<()> {
        let this = this.value();
        set_fields(rt, this, &BASE_FIELDS, args, 0)?;
        set_fields(rt, this, &MS_FIELDS, args, BASE_FIELDS.len())
    }
}

/// Node's `BigIntStats` (`{ bigint: true }`): BigInts, with nanosecond times as well.
pub(crate) struct BigIntStats;

#[native(js, open, module = "fs", extends = StatsBase, fields = [
    "dev", "mode", "nlink", "uid", "gid", "rdev", "blksize", "ino", "size", "blocks",
    "atimeMs", "mtimeMs", "ctimeMs", "birthtimeMs", "atimeNs", "mtimeNs", "ctimeNs", "birthtimeNs",
])]
impl BigIntStats {}

/// Node's `StatFs` (`fs.statfs`): the file system's counters, numbers or (`bigint`) BigInts.
pub(crate) struct StatFs;

#[native(js, open, module = "fs", fields = ["type", "bsize", "frsize", "blocks", "bfree", "bavail", "files", "ffree"])]
impl StatFs {
    /// `new StatFs(type, bsize, frsize, blocks, bfree, bavail, files, ffree)`.
    #[constructor]
    fn new(this: This, rt: &mut Rt, args: &[Value]) -> PyResult<()> {
        set_fields(rt, this.value(), &STATFS_FIELDS, args, 0)
    }
}

/// Node's `fs.Dirent`: a directory entry's name, its directory and its type.
pub(crate) struct Dirent;

#[native(js, open, module = "fs", fields = ["name", "path", "parentPath", "[type]"])]
impl Dirent {
    /// `new Dirent(name, type, parentPath)`.
    #[constructor]
    fn new(this: This, rt: &mut Rt, name: Value, kind: Value, parent: Value) -> PyResult<()> {
        let this = this.value();
        NAME.set(rt, this, name)?;
        PATH.set(rt, this, parent)?;
        PARENT_PATH.set(rt, this, parent)?;
        let key = TYPE.get(rt)?;
        super::set(rt, this, key, kind)
    }

    /// Whether the entry is a regular file.
    fn is_file(this: This, rt: &mut Rt) -> PyResult<bool> {
        dirent_is(rt, this.value(), UV_DIRENT_FILE)
    }

    /// Whether the entry is a directory.
    fn is_directory(this: This, rt: &mut Rt) -> PyResult<bool> {
        dirent_is(rt, this.value(), UV_DIRENT_DIR)
    }

    /// Whether the entry is a symbolic link.
    fn is_symbolic_link(this: This, rt: &mut Rt) -> PyResult<bool> {
        dirent_is(rt, this.value(), UV_DIRENT_LINK)
    }

    /// Whether the entry is a FIFO.
    #[native(js = "isFIFO")]
    fn is_fifo(this: This, rt: &mut Rt) -> PyResult<bool> {
        dirent_is(rt, this.value(), UV_DIRENT_FIFO)
    }

    /// Whether the entry is a socket.
    fn is_socket(this: This, rt: &mut Rt) -> PyResult<bool> {
        dirent_is(rt, this.value(), UV_DIRENT_SOCKET)
    }

    /// Whether the entry is a character device.
    fn is_character_device(this: This, rt: &mut Rt) -> PyResult<bool> {
        dirent_is(rt, this.value(), UV_DIRENT_CHAR)
    }

    /// Whether the entry is a block device.
    fn is_block_device(this: This, rt: &mut Rt) -> PyResult<bool> {
        dirent_is(rt, this.value(), UV_DIRENT_BLOCK)
    }
}

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("existsSync", NativeFn::Positional { min: 0, max: 1, f: exists_sync }),
    MethodDef::method("statSync", NativeFn::Positional { min: 0, max: 2, f: stat_sync }),
    MethodDef::method("lstatSync", NativeFn::Positional { min: 0, max: 2, f: lstat_sync }),
    MethodDef::method("fstatSync", NativeFn::Positional { min: 0, max: 2, f: fstat_sync }),
    MethodDef::method("statsOf", NativeFn::Positional { min: 2, max: 2, f: stats_of }),
];

/// `direntType`: libuv's directory entry type of `S_IFMT` bits (`UV_DIRENT_UNKNOWN`, 0, for
/// none).
fn dirent_type(mode: u32) -> i64 {
    match mode as i32 & S_IFMT {
        S_IFREG => UV_DIRENT_FILE,
        S_IFDIR => UV_DIRENT_DIR,
        S_IFLNK => UV_DIRENT_LINK,
        S_IFIFO => UV_DIRENT_FIFO,
        S_IFSOCK => UV_DIRENT_SOCKET,
        S_IFCHR => UV_DIRENT_CHAR,
        S_IFBLK => UV_DIRENT_BLOCK,
        _ => 0,
    }
}

/// Fills `internal:node/fs`: the classes and the functions.
pub(super) fn export(vm: &mut VmThread, module: Value) -> PyResult<()> {
    for (name, class) in [
        ("StatsBase", StatsBase::JS.install(vm)?),
        ("Stats", Stats::JS.install(vm)?),
        ("BigIntStats", BigIntStats::JS.install(vm)?),
        ("Dirent", Dirent::JS.install(vm)?),
        ("StatFs", StatFs::JS.install(vm)?),
        ("FileHandle", handle::FileHandle::JS.install(vm)?),
    ] {
        super::export(&mut vm.rt, module, name, class)?;
    }
    export_functions(&mut vm.rt, module, FUNCTIONS)?;
    sync::export(vm, module)?;
    forms::export(vm, module)?;
    io::export(vm, module)?;
    handle::export(vm, module)
}

/// What a callback or promise request's result becomes ([`fs_native::NodeFinish`]).
pub(in crate::js_runtime) enum Shape {
    /// `undefined`.
    Unit,
    /// The operation's value as it is (a descriptor, a path).
    Value,
    /// A `Stats` (`BigIntStats` with `bigint`) of the `stat` result; with `quiet`, a missing
    /// entry is `undefined` (`throwIfNoEntry: false`).
    Stats { bigint: bool, quiet: bool },
    /// A path result in this encoding (`undefined`: the string itself).
    Encoded(Value),
    /// Python `bytes` decoded as this encoding (`undefined`: UTF-8).
    Decoded(Value),
    /// A file's contents: a `Buffer` (encoding `undefined`, `null` or `"buffer"`), or a
    /// string in this encoding.
    Contents(Value),
    /// One read copied into the view `buffer` at `offset`: `{ bytesRead, buffer }` (a
    /// `FileHandle`'s `read`).
    ReadInto { buffer: Value, offset: usize },
    /// One read scattered over `views`, the views of the array `buffers` as they were at the
    /// call: `{ bytesRead, buffers }`.
    ReadVector { buffers: Value, views: Value },
    /// A write's count: `{ bytesWritten, buffer }`.
    Wrote(Value),
    /// A vectored write's count: `{ bytesWritten, buffers }`.
    WroteVector(Value),
    /// `readdir`'s entries of the path the request names: names in `encoding` (`undefined`:
    /// strings), or with `typed` `Dirent`s; a recursive listing's names are relative paths.
    Entries { encoding: Value, typed: bool },
    /// A `StatFs` of the `statfs` counters (numbers, or BigInts as the job made them).
    StatFs,
    /// A `FileHandle` owning the opened descriptor.
    Handle,
}

impl Shape {
    /// The values the shape keeps alive while its request is pending.
    pub(in crate::js_runtime) fn values(&self) -> [Value; 2] {
        match self {
            Self::Encoded(value)
            | Self::Decoded(value)
            | Self::Contents(value)
            | Self::Wrote(value)
            | Self::WroteVector(value)
            | Self::ReadInto { buffer: value, .. }
            | Self::Entries { encoding: value, .. } => [*value, Value::UNDEFINED],
            Self::ReadVector { buffers, views } => [*buffers, *views],
            Self::Unit | Self::Value | Self::Stats { .. } | Self::StatFs | Self::Handle => [Value::UNDEFINED; 2],
        }
    }
}

/// `{ __proto__: null, <counted>: count, <key>: value }`, the result objects of a
/// `FileHandle`'s reads and writes (`{ bytesRead, buffer }`, …).
pub(super) fn io_result(rt: &mut Rt, counted: &'static Key, count: Value, key: &'static Key, value: Value) -> PyResult<Value> {
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, count);
        roots.set(1, value);
        let result = super::new_null_object(rt)?;
        roots.set(2, result);
        let counted = counted.get(rt)?;
        super::set(rt, roots[2], counted, roots[0])?;
        let key = key.get(rt)?;
        super::set(rt, roots[2], key, roots[1])?;
        Ok(roots[2])
    })
}

/// `{ bytesWritten, <key>: value }` of a write's count.
fn written(rt: &mut Rt, count: Value, key: &'static Key, value: Value) -> PyResult<Value> {
    io_result(rt, &BYTES_WRITTEN, count, key, value)
}

/// A Node `Buffer` wrapping `bytes`'s backing store without copying (`node:buffer` loads on
/// first use).
fn buffer_from_vec(rt: &mut Rt, bytes: Vec<u8>) -> PyResult<Value> {
    static FROM: Key = Key::name("from");
    let ctor = super::export_of(vm_of(rt), "node:buffer", "Buffer")?;
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, ctor);
        let u8 = crate::js_runtime::buffers::uint8_from_vec(rt, bytes)?;
        roots.set(1, u8);
        let buf_key = BUFFER.get(rt)?;
        let ab = get_prop(rt, roots[1], buf_key)?;
        roots.set(2, ab);
        let from_key = FROM.get(rt)?;
        super::call_method(rt, roots[0], from_key, &[roots[2]])
    })
}

/// A file's contents as [`Shape::Contents`] makes them: a `Buffer` over `data` (encoding
/// `undefined`, `null` or `"buffer"`), UTF-8 text, or the `Buffer`'s `toString(encoding)`.
///
/// # Errors
/// Allocation failures; what `toString` throws.
pub(in crate::js_runtime) fn contents(rt: &mut Rt, data: Vec<u8>, encoding: Value) -> PyResult<Value> {
    if sync::is_utf8(encoding) {
        return crate::js_runtime::buffers::decode_bytes(
            rt,
            &data,
            0,
            data.len() as i64,
            crate::js_runtime::buffers::ByteDecode::Utf8,
            0,
        );
    }
    let buffer = buffer_from_vec(rt, data)?;
    if super::is_nullish(encoding) || super::str_is(encoding, "buffer") {
        return Ok(buffer);
    }
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, buffer);
        roots.set(1, encoding);
        let key = TO_STRING.get(rt)?;
        super::call_method(rt, roots[0], key, &[roots[1]])
    })
}

/// Copies one read's `data` into the view `buffer` at `offset`: `{ bytesRead, buffer }`.
///
/// # Errors
/// `TypeError` when the view was detached or shrank below the read meanwhile.
pub(in crate::js_runtime) fn read_into(rt: &mut Rt, data: &[u8], buffer: Value, offset: usize) -> PyResult<Value> {
    if !data.is_empty() {
        let copied = crate::js_runtime::buffers::with_target(rt, buffer, |target| {
            let end = offset.checked_add(data.len()).filter(|end| *end <= target.len())?;
            target[offset..end].copy_from_slice(data);
            Some(())
        })?;
        if copied.is_none() {
            return Err(type_error(rt, "The buffer shrank while the file was read"));
        }
    }
    io_result(rt, &BYTES_READ, super::number(data.len() as f64), &BUFFER, buffer)
}

/// Scatters one read's `data` over `views` in order: `{ bytesRead, buffers }`.
///
/// # Errors
/// `TypeError` when a view was detached meanwhile.
pub(in crate::js_runtime) fn read_vector(rt: &mut Rt, data: &[u8], buffers: Value, views: Value) -> PyResult<Value> {
    let views = Gc::<objects::list::List>::exact(views).expect("the captured views");
    let mut offset = 0;
    for index in 0..objects::list::len(views) {
        if offset == data.len() {
            break;
        }
        let view = objects::list::item_at(views, index).expect("in range");
        offset += crate::js_runtime::buffers::with_target(rt, view, |target| {
            let count = target.len().min(data.len() - offset);
            target[..count].copy_from_slice(&data[offset..offset + count]);
            count
        })?;
    }
    io_result(rt, &BYTES_READ, super::number(data.len() as f64), &BUFFERS, buffers)
}

/// `readdir`'s result ([`Shape::Entries`]) of `tree`: each directory's path relative to the
/// requested one (`finish.path`; empty for itself) and its entries. Names are relative paths
/// below the first directory; `Dirent`s name the directory they are in, the requested path
/// as given or `path.join`ed with the relative one.
///
/// # Errors
/// Allocation failures; what converting to the encoding throws.
pub(in crate::js_runtime) fn entries(
    rt: &mut Rt,
    tree: Vec<(Vec<u8>, Vec<(Vec<u8>, u32)>)>,
    finish: &fs_native::NodeFinish,
) -> PyResult<Value> {
    let Shape::Entries { encoding, typed } = finish.shape else {
        unreachable!("an entries shape");
    };
    let root = finish.path;
    let total = tree.iter().map(|(_, entries)| entries.len()).sum();
    let result = objects::list::with_capacity(rt, total)?;
    let result_value = result.value(rt);
    abi::rooted(rt, 4, |rt, roots| {
        roots.set(0, result_value);
        roots.set(1, root);
        roots.set(2, encoding);
        let separator = if cfg!(windows) { b'\\' } else { b'/' };
        for (relative, entries) in tree {
            let parent = if !typed {
                Value::UNDEFINED
            } else if relative.is_empty() {
                roots[1]
            } else {
                let relative = fs_native::path_text(rt, &relative)?;
                call_export(rt, "node:path", "join", &[roots[1], relative])?
            };
            roots.set(3, parent);
            for (entry, bits) in entries {
                let shown = if typed || relative.is_empty() {
                    entry
                } else {
                    let mut joined = Vec::with_capacity(relative.len() + entry.len() + 1);
                    joined.extend_from_slice(&relative);
                    joined.push(separator);
                    joined.extend_from_slice(&entry);
                    joined
                };
                let shown = entry_name(rt, shown, roots[2])?;
                let item = if typed { new_dirent(rt, shown, dirent_type(bits), roots[3])? } else {
                    shown
                };
                objects::list::append(rt, Gc::<objects::list::List>::exact(roots[0]).expect("the result"), item)?;
            }
        }
        Ok(roots[0])
    })
}

/// `new Dirent(name, type, parentPath)` without the generic constructor call: an instance of
/// the class with the fields its constructor sets, in its order.
fn new_dirent(rt: &mut Rt, entry: Value, kind: i64, parent: Value) -> PyResult<Value> {
    let class = Dirent::JS.install(vm_of(rt))?;
    let class = Gc::<objects::typeobj::Type>::downcast(class).expect("an open class is a type");
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, entry);
        roots.set(1, parent);
        let this = objects::instance::new(rt, class)?;
        roots.set(2, this);
        NAME.set(rt, roots[2], roots[0])?;
        PATH.set(rt, roots[2], roots[1])?;
        PARENT_PATH.set(rt, roots[2], roots[1])?;
        let key = TYPE.get(rt)?;
        super::set(rt, roots[2], key, sync::small(kind))?;
        Ok(roots[2])
    })
}

/// A directory entry's name in `encoding`: the file system's text (`undefined` or UTF-8),
/// its bytes as a `Buffer` (`"buffer"`), or that `Buffer`'s `toString(encoding)`.
fn entry_name(rt: &mut Rt, name: Vec<u8>, encoding: Value) -> PyResult<Value> {
    if encoding.is_undefined() || sync::is_utf8(encoding) {
        return fs_native::path_text(rt, &name);
    }
    contents(rt, name, encoding)
}

/// `rm`'s `ERR_FS_EISDIR` for the directory `path`, thrown.
pub(in crate::js_runtime) fn is_directory_error(rt: &mut Rt, path: Value) -> Raised {
    match sync::args_helper(rt, "rmDirectoryError", &[path]) {
        Ok(error) => super::throw(rt, error),
        Err(raised) => raised,
    }
}

/// Releases the reference a settled request held on `handle` (Node's `FileHandle[kUnref]`).
///
/// # Errors
/// Submitting the close a last release makes.
pub(in crate::js_runtime) fn release_handle(rt: &mut Rt, handle: Value) -> PyResult<()> {
    handle::unref(rt, handle)
}

/// The value a finished callback or promise request settles with.
///
/// # Errors
/// What a conversion throws (an encoding the result cannot take).
pub(in crate::js_runtime) fn shape_result(rt: &mut Rt, value: Value, finish: &fs_native::NodeFinish) -> PyResult<Value> {
    match finish.shape {
        Shape::Unit => Ok(Value::UNDEFINED),
        Shape::Value => Ok(value),
        Shape::Wrote(buffer) => written(rt, value, &BUFFER, buffer),
        Shape::WroteVector(buffers) => written(rt, value, &BUFFERS, buffers),
        Shape::StatFs => abi::rooted(rt, 9, |rt, roots| {
            roots.set(8, value);
            for (index, field) in STATFS_FIELDS.iter().enumerate() {
                let key = field.key(rt)?;
                let counter = get_prop(rt, roots[8], key)?;
                roots.set(index, counter);
            }
            let class = StatFs::JS.install(vm_of(rt))?;
            let args: Vec<Value> = (0..8).map(|index| roots[index]).collect();
            construct(rt, class, &args)
        }),
        Shape::Handle => {
            let class = handle::FileHandle::JS.install(vm_of(rt))?;
            abi::rooted(rt, 1, |rt, roots| {
                roots.set(0, value);
                construct(rt, class, &[roots[0]])
            })
        }
        Shape::Contents(_) | Shape::ReadInto { .. } | Shape::ReadVector { .. } | Shape::Entries { .. } => {
            unreachable!("fs_native shapes raw contents, reads and entries")
        }
        Shape::Stats { bigint, .. } => stats_from_object(rt, value, bigint),
        Shape::Encoded(encoding) if encoding.is_undefined() => Ok(value),
        Shape::Encoded(encoding) => call_export(rt, "internal:fs/args", "encodedPath", &[value, encoding]),
        Shape::Decoded(encoding) => {
            if encoding.is_undefined() {
                let data = Gc::<objects::bytes::Bytes>::downcast(value).expect("a bytes result");
                let data = objects::bytes::as_bytes(&data).to_vec();
                let replace = objects::intern::intern_static(rt, "replace")?;
                return objects::bytes::decode(rt, &data, Value::MISSING, replace);
            }
            call_export(rt, "internal:fs/args", "decode", &[value, encoding])
        }
    }
}

/// The value a failed callback or promise request settles with: `undefined` for a missing
/// entry a quiet `stat` asks about, else Node's error, thrown.
///
/// # Errors
/// Node's error for the failed call.
pub(in crate::js_runtime) fn settle_error(rt: &mut Rt, error: std::io::Error, finish: &fs_native::NodeFinish) -> PyResult<Value> {
    if matches!(finish.shape, Shape::Stats { quiet: true, .. }) && error.raw_os_error() == Some(libc::ENOENT) {
        return Ok(Value::UNDEFINED);
    }
    Err(uv_error(rt, error, finish.syscall, finish.path, finish.dest))
}

/// Sets `fields` from `args[start..]` (`undefined` past the end), in order.
fn set_fields(rt: &mut Rt, this: Value, fields: &[&'static Field], args: &[Value], start: usize) -> PyResult<()> {
    for (index, field) in fields.iter().enumerate() {
        field.set(rt, this, arg(args, start + index))?;
    }
    Ok(())
}

/// `(Number(this.mode) & S_IFMT) === kind`.
fn is_kind(rt: &mut Rt, this: Value, kind: i32) -> PyResult<bool> {
    let mode = MODE.get(rt, this)?;
    let bits = if let Some(integer) = bigint::integer(mode) {
        let number = bigint::to_f64(rt, integer);
        js_to_int32(rt, Value::from_f64(number))?
    } else {
        js_to_int32(rt, mode)?
    };
    Ok(bits & S_IFMT == kind)
}

/// `this[kType] === kind`.
fn dirent_is(rt: &mut Rt, this: Value, kind: i64) -> PyResult<bool> {
    let key = TYPE.get(rt)?;
    let value = super::get(rt, this, key)?;
    Ok((value.is_int() && value.as_int() == kind) || (value.is_float() && value.as_f64() == kind as f64))
}

/// `new Date(Number(this[field]))`, with the intrinsic `Date`.
fn date_of(rt: &mut Rt, this: Value, field: &'static Field) -> PyResult<Value> {
    let ms = field.get(rt, this)?;
    let ms = if let Some(integer) = bigint::integer(ms) {
        Value::from_f64(bigint::to_f64(rt, integer))
    } else {
        ms
    };
    let Some(date) = type_rt(rt, &crate::js_runtime::date::JS_DATE_TYPE) else {
        return Err(type_error(rt, "Date is not installed"));
    };
    let date = date.value(rt);
    construct(rt, date, &[ms])
}

/// `fs.existsSync(path)`: whether `access(path, F_OK)` succeeds; a path argument Node
/// refuses does not exist.
fn exists_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let path = match path_named(rt, arg(args, 0), "path") {
        Ok(path) => path,
        Err(_) => {
            rt.clear_exception();
            return Ok(Value::FALSE);
        }
    };
    let exists = abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, path);
        Ok(fs_native::exists_now(rt, roots[0]))
    })?;
    Ok(Value::from_bool(exists))
}

/// `fs.statSync(path, options)`.
fn stat_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    stat_path(rt, arg(args, 0), arg(args, 1), "stat", true)
}

/// `fs.lstatSync(path, options)`.
fn lstat_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    stat_path(rt, arg(args, 0), arg(args, 1), "lstat", false)
}

/// `stat`/`lstat` of a path argument: its `Stats` (`BigIntStats` with `bigint: true`), or
/// `undefined` for a missing entry with `throwIfNoEntry: false`.
fn stat_path(rt: &mut Rt, path: Value, options: Value, syscall: &'static str, follow: bool) -> PyResult<Value> {
    let path = path_named(rt, path, "path")?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, path);
        let bigint = option_is(rt, options, &BIGINT, Value::TRUE)?;
        let quiet = option_is(rt, options, &THROW_IF_NO_ENTRY, Value::FALSE)?;
        match fs_native::stat_now(rt, StatOf::Path { path: roots[0], follow })? {
            Ok(st) => stats_value(rt, &st, bigint),
            Err(error) if quiet && error.raw_os_error() == Some(libc::ENOENT) => Ok(Value::UNDEFINED),
            Err(error) => Err(uv_error(rt, error, syscall, roots[0], Value::UNDEFINED)),
        }
    })
}

/// `fs.fstatSync(fd, options)`.
fn fstat_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = arg(args, 0);
    let descriptor = descriptor_arg(rt, fd)?;
    let bigint = option_is(rt, arg(args, 1), &BIGINT, Value::TRUE)?;
    match fs_native::stat_now(rt, StatOf::Fd(descriptor))? {
        Ok(st) => stats_value(rt, &st, bigint),
        Err(error) => Err(uv_error(rt, error, "fstat", Value::UNDEFINED, Value::UNDEFINED)),
    }
}

/// A descriptor argument, validated as Node's `validateInt32(fd, "fd", 0)` does.
fn descriptor_arg(rt: &mut Rt, fd: Value) -> PyResult<libc::c_int> {
    if fd.is_int() && (0..=i64::from(i32::MAX)).contains(&fd.as_int()) {
        return Ok(libc::c_int::try_from(fd.as_int()).expect("checked range"));
    }
    let label = name(rt, "fd")?;
    super::validate(rt, "validateInt32", &[fd, label, Value::int(0).expect("small")])?;
    js_to_int32(rt, fd)
}

/// `statsOf(st, bigint)`: the `Stats` (or `BigIntStats`) of a `stat` result object from
/// `internal:fs`'s `submit`/`runSync` (`st_*` keys, as `os.stat_result` names them).
fn stats_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    stats_from_object(rt, args[0], args[1] == Value::TRUE)
}

/// The `Stats` (or `BigIntStats` with `bigint`) of a `stat` result object.
fn stats_from_object(rt: &mut Rt, st: Value, bigint: bool) -> PyResult<Value> {
    // A missing field (an embedded file's metadata has no `st_birthtime_ns`) reads as zero.
    let get = |rt: &mut Rt, key: &'static str| -> PyResult<i128> {
        let key = name(rt, key)?;
        let value = get_prop(rt, st, key)?;
        Ok(int::small(value)
            .or_else(|| crate::js_runtime::ops_helpers::number_of(value).map(|n| n as i128))
            .unwrap_or_default())
    };
    let time = |ns: i128| (ns.div_euclid(1_000_000_000) as i64, ns.rem_euclid(1_000_000_000) as i64);
    let fields = Stat {
        dev: get(rt, "st_dev")?,
        mode: get(rt, "st_mode")? as u32,
        nlink: get(rt, "st_nlink")? as u64,
        uid: get(rt, "st_uid")? as u32,
        gid: get(rt, "st_gid")? as u32,
        rdev: get(rt, "st_rdev")?,
        blksize: get(rt, "st_blksize")? as i64,
        ino: get(rt, "st_ino")? as u128,
        size: get(rt, "st_size")? as i64,
        blocks: get(rt, "st_blocks")? as i64,
        atime: time(get(rt, "st_atime_ns")?),
        mtime: time(get(rt, "st_mtime_ns")?),
        ctime: time(get(rt, "st_ctime_ns")?),
        birth: get_birth(rt, st)?.map(time),
    };
    stats_value(rt, &fields, bigint)
}

/// `st.st_birthtime_ns` of a stat result object, when it has one.
fn get_birth(rt: &mut Rt, st: Value) -> PyResult<Option<i128>> {
    let key = name(rt, "st_birthtime_ns")?;
    let value = get_prop(rt, st, key)?;
    Ok(int::small(value))
}

/// The `Stats` (or `BigIntStats`) of `st`, as Node's `getStatsFromBinding` makes them.
fn stats_value(rt: &mut Rt, st: &Stat, bigint: bool) -> PyResult<Value> {
    let ns = |(seconds, nanoseconds): (i64, i64)| i128::from(seconds) * 1_000_000_000 + i128::from(nanoseconds);
    if !bigint {
        let ms = |time| ns(time) as f64 / 1e6;
        // `st_birthtime * 1000`, `st_birthtime` being `seconds + nanoseconds * 1e-9`.
        let birth = st.birth.map_or_else(|| ms(st.ctime), |(seconds, nanoseconds)| {
            (seconds as f64 + nanoseconds as f64 * 1e-9) * 1000.0
        });
        let args = [
            number(st.dev as f64),
            number(f64::from(st.mode)),
            number(st.nlink as f64),
            number(f64::from(st.uid)),
            number(f64::from(st.gid)),
            number(st.rdev as f64),
            number(st.blksize as f64),
            number(st.ino as f64),
            number(st.size as f64),
            number(st.blocks as f64),
            number(ms(st.atime)),
            number(ms(st.mtime)),
            number(ms(st.ctime)),
            number(birth),
        ];
        let class = Stats::JS.install(vm_of(rt))?;
        let ty = Gc::<objects::typeobj::Type>::downcast(class).expect("Stats class");
        return new_stats_fast(rt, ty, args);
    }
    let birth = st.birth.unwrap_or(st.ctime);
    let wholes: [i128; 18] = [
        st.dev,
        i128::from(st.mode),
        i128::from(st.nlink),
        i128::from(st.uid),
        i128::from(st.gid),
        st.rdev,
        i128::from(st.blksize),
        st.ino as i128,
        i128::from(st.size),
        i128::from(st.blocks),
        ns(st.atime) / 1_000_000,
        ns(st.mtime) / 1_000_000,
        ns(st.ctime) / 1_000_000,
        ns(birth) / 1_000_000,
        ns(st.atime),
        ns(st.mtime),
        ns(st.ctime),
        ns(birth),
    ];
    abi::rooted(rt, wholes.len() + 1, |rt, roots| {
        for (index, whole) in wholes.into_iter().enumerate() {
            let integer = int::from_i128(rt, whole)?;
            roots.set(index, bigint::from_int(rt, integer)?);
        }
        let class = BigIntStats::JS.install(vm_of(rt))?;
        let base: [Value; 10] = core::array::from_fn(|index| roots[index]);
        let stats = construct(rt, class, &base)?;
        roots.set(wholes.len(), stats);
        for (index, field) in MS_FIELDS.iter().chain(NS_FIELDS.iter()).enumerate() {
            field.set(rt, roots[wholes.len()], roots[BASE_FIELDS.len() + index])?;
        }
        Ok(roots[wholes.len()])
    })
}

/// Allocates a `Stats` instance and populates its 14 numeric fields directly into inline
/// slots once `Stats`'s type version and `Object.prototype`'s keys version are proven clean.
fn new_stats_fast(rt: &mut Rt, ty: Gc<objects::typeobj::Type>, values: [Value; 14]) -> PyResult<Value> {
    static STATS_TYPE_VER: StateKey = StateKey::new("js.node.fs.statsTypeVer");
    static STATS_PROTO_VER: StateKey = StateKey::new("js.node.fs.statsProtoVer");
    let ty_ver = ty.version.get();
    let proto = Gc::<objects::dict::Dict>::exact(state_rt(rt, &JS_OBJECT_PROTO_KEY));
    if ty_ver != 0
        && let Some(proto) = proto
    {
        let proto_ver = objects::dict::keys_version(rt, proto);
        let cached_ty = state_rt(rt, &STATS_TYPE_VER);
        let cached_proto = state_rt(rt, &STATS_PROTO_VER);
        if cached_ty.is_int()
            && cached_ty.as_int() == i64::from(ty_ver)
            && cached_proto.is_int()
            && cached_proto.as_int() == i64::from(proto_ver)
        {
            let this = objects::instance::new(rt, ty)?;
            for (index, value) in values.into_iter().enumerate() {
                let stored = objects::instance::set_inline_value(rt, this, index as u32, value);
                debug_assert!(stored, "Stats inline slot {index} out of range");
            }
            return Ok(this);
        }
    }
    abi::rooted(rt, 1, |rt, roots| {
        let this = objects::instance::new(rt, ty)?;
        roots.set(0, this);
        set_fields(rt, roots[0], &BASE_FIELDS, &values, 0)?;
        set_fields(rt, roots[0], &MS_FIELDS, &values, BASE_FIELDS.len())?;
        let new_ty_ver = ty.version.get();
        if new_ty_ver != 0
            && objects::instance::capacity(rt, ty) >= 14
            && let Some(proto) = Gc::<objects::dict::Dict>::exact(state_rt(rt, &JS_OBJECT_PROTO_KEY))
        {
            let mut clean = true;
            for (index, field) in BASE_FIELDS.iter().chain(MS_FIELDS.iter()).enumerate() {
                let key = field.key(rt)?;
                let Some(key_str) = Gc::<Str>::exact(key) else {
                    clean = false;
                    break;
                };
                if objects::attrs::key_index(ty, key_str) != Some(index)
                    || objects::instance::inline_value(roots[0], index as u32).is_none()
                    || objects::dict::lookup_fast(rt, proto, key) != Some(None)
                {
                    clean = false;
                    break;
                }
            }
            if clean {
                let proto_ver = objects::dict::keys_version(rt, proto);
                let vm = vm_of(rt);
                vm.set_state(&STATS_TYPE_VER, Value::int(i64::from(new_ty_ver)).expect("u32 fits int"));
                vm.set_state(&STATS_PROTO_VER, Value::int(i64::from(proto_ver)).expect("u32 fits int"));
            }
        }
        Ok(roots[0])
    })
}

/// Whether `options[key] === expected` (`undefined` options read nothing).
fn option_is(rt: &mut Rt, options: Value, key: &'static Key, expected: Value) -> PyResult<bool> {
    if super::is_nullish(options) {
        return Ok(false);
    }
    let key = key.get(rt)?;
    Ok(get_prop(rt, options, key)? == expected)
}

/// The path string of a path argument named `label` in Node's errors: a string without a
/// NUL as it is, anything else through `internal:fs/args`' `toPath` (a `Buffer`'s file system
/// decoding, a file `URL`'s path, Node's errors).
fn path_named(rt: &mut Rt, path: Value, label: &'static str) -> PyResult<Value> {
    if let Some(text) = Gc::<Str>::exact(path)
        && !match string::narrow_units(&text) {
            Some(units) => units.contains(&0),
            None => string::code_points(text).any(|point| point == 0),
        }
    {
        return Ok(path);
    }
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, path);
        let label = name(rt, label)?;
        call_export(rt, "internal:fs/args", "toPath", &[roots[0], label])
    })
}

/// Throws Node's error for a failed system call (`uvException`: `ENOENT: no such file or
/// directory, stat 'x'` with `errno`, `code`, `syscall`, `path` and, for two-path calls,
/// `dest`). `undefined` leaves `path` or `dest` out.
fn uv_error(rt: &mut Rt, error: std::io::Error, syscall: &'static str, path: Value, dest: Value) -> Raised {
    let exception = fs_native::os_error(rt, error);
    let thrown = abi::rooted(rt, 4, |rt, roots| {
        roots.set(0, exception);
        roots.set(1, path);
        roots.set(2, dest);
        let syscall = name(rt, syscall)?;
        roots.set(3, syscall);
        let args = [roots[0], roots[3], roots[1], roots[2]];
        let count = if !roots[2].is_undefined() {
            4
        } else if !roots[1].is_undefined() {
            3
        } else {
            2
        };
        call_export(rt, "internal:errors", "uvException", &args[..count])
    });
    match thrown {
        Err(raised) => raised,
        Ok(_) => type_error(rt, "uvException returned instead of throwing"),
    }
}
