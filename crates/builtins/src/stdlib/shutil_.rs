//! `shutil`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.11; ADR 0217).
//!
//! Every function and class is the source's, compiled at build time with the source's line
//! numbers (`shutil_/members.py`), the platform variants (`_copyxattr`, `_rmtree_islink`)
//! chosen by the source's own `if` statements. The module-level statements run here, in the
//! source's order. The source imports `zlib`, `bz2`, `lzma` and `compression.zstd` and deletes
//! them again only to set `_ZLIB_SUPPORTED` and its siblings: the port sets each flag to
//! whether that import would succeed, from `sys.modules` and the native modules this
//! interpreter provides, without loading the four modules and the `compression` package.

use objects::compare::RichOp;
use objects::{Gc, PyResult, dict, list, number, string, tuple};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, call_method, equals, has_attr, import, lookup, members, reserve, resolve, set_attr, extend_strs, str_list, with_texts};

/// The `shutil` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "shutil",
    doc: Some(
        "Utility functions for copying and archiving files and directory trees.\n\nXXX The functions here don't copy the resource fork or other metadata on Mac.\n\n",
    ),
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 82] = [
    "os", "sys", "stat", "fnmatch", "collections", "errno",
    "_ZLIB_SUPPORTED", "_BZ2_SUPPORTED", "_LZMA_SUPPORTED", "_ZSTD_SUPPORTED", "_WINDOWS", "posix",
    "nt", "_winapi", "COPY_BUFSIZE", "_USE_CP_SENDFILE", "_USE_CP_COPY_FILE_RANGE", "_HAS_FCOPYFILE",
    "_WIN_DEFAULT_PATHEXT", "__all__", "Error", "SameFileError", "SpecialFileError", "ReadError",
    "RegistryError", "_GiveupOnFastCopy", "_fastcopy_fcopyfile", "_determine_linux_fastcopy_blocksize",
    "_fastcopy_copy_file_range", "_fastcopy_sendfile",
    "_copyfileobj_readinto", "copyfileobj", "_samefile", "_stat", "_islink", "copyfile",
    "copymode", "_copyxattr", "copystat", "copy", "copy2", "ignore_patterns",
    "_copytree", "copytree", "_rmtree_islink", "_rmtree_unsafe", "_rmtree_safe_fd", "_rmtree_safe_fd_step",
    "_use_fd_functions", "_rmtree_impl", "rmtree", "_basename", "move", "_destinsrc",
    "_is_immutable", "_get_gid", "_get_uid", "_make_tarball", "_make_zipfile", "_ARCHIVE_FORMATS",
    "get_archive_formats", "register_archive_format", "unregister_archive_format", "make_archive",
    "get_unpack_formats", "_check_unpack_options",
    "register_unpack_format", "unregister_unpack_format", "_ensure_directory", "_unpack_zipfile",
    "_unpack_tarfile", "_UNPACK_FORMATS",
    "_find_unpack_format", "unpack_archive", "_ntuple_diskusage", "disk_usage", "chown", "get_terminal_size",
    "_access_check", "_win_path_needs_curdir", "which", "__getattr__",
];

/// `__all__` as the source first binds it.
const ALL: [&str; 23] = [
    "copyfileobj", "copyfile", "copymode", "copystat", "copy", "copy2",
    "copytree", "move", "rmtree", "Error", "SpecialFileError",
    "make_archive", "get_archive_formats",
    "register_archive_format", "unregister_archive_format",
    "get_unpack_formats", "register_unpack_format",
    "unregister_unpack_format", "unpack_archive",
    "ignore_patterns", "chown", "which", "get_terminal_size",
];

/// The compression flags: `(flag, modules the source's import loads, native module)`. The
/// import succeeds unless one of the modules is blocked in `sys.modules` (`None`) or the
/// native module is missing; a module already imported settles it.
const COMPRESSION: [(&str, &[&str], &str); 4] = [
    ("_ZLIB_SUPPORTED", &["zlib"], "zlib"),
    ("_BZ2_SUPPORTED", &["compression", "compression._common", "compression._common._streams", "bz2"], "_bz2"),
    ("_LZMA_SUPPORTED", &["compression", "compression._common", "compression._common._streams", "lzma"], "_lzma"),
    ("_ZSTD_SUPPORTED", &["compression", "compression._common", "compression._common._streams", "compression.zstd"], "_zstd"),
];

/// The archive formats each flag adds to `_ARCHIVE_FORMATS`: `(flag, name, compress, description)`;
/// `None` for `compress` is the `zip` format (`_make_zipfile`).
const ARCHIVE_FORMATS: [(&str, &str, Option<&str>, &str); 5] = [
    ("_ZLIB_SUPPORTED", "gztar", Some("gzip"), "gzip'ed tar-file"),
    ("_ZLIB_SUPPORTED", "zip", None, "ZIP file"),
    ("_BZ2_SUPPORTED", "bztar", Some("bzip2"), "bzip2'ed tar-file"),
    ("_LZMA_SUPPORTED", "xztar", Some("xz"), "xz'ed tar-file"),
    ("_ZSTD_SUPPORTED", "zstdtar", Some("zst"), "zstd'ed tar-file"),
];

/// The unpack formats each flag adds to `_UNPACK_FORMATS`: `(flag, name, extensions, description)`.
const UNPACK_FORMATS: [(&str, &str, &[&str], &str); 4] = [
    ("_ZLIB_SUPPORTED", "gztar", &[".tar.gz", ".tgz"], "gzip'ed tar-file"),
    ("_BZ2_SUPPORTED", "bztar", &[".tar.bz2", ".tbz2"], "bzip2'ed tar-file"),
    ("_LZMA_SUPPORTED", "xztar", &[".tar.xz", ".txz"], "xz'ed tar-file"),
    ("_ZSTD_SUPPORTED", "zstdtar", &[".tar.zst", ".tzst"], "zstd'ed tar-file"),
];

/// Builds `shutil` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    for name in ["os", "sys", "stat", "fnmatch", "collections", "errno"] {
        let module = import(vm, name)?;
        bind(vm, namespace, name, module)?;
    }
    let os = lookup(vm, namespace, "os")?.unwrap_or(Value::NONE);
    let sys = lookup(vm, namespace, "sys")?.unwrap_or(Value::NONE);
    for (flag, modules, native) in COMPRESSION {
        let supported = importable(vm, sys, modules, native)?;
        bind(vm, namespace, flag, Value::from_bool(supported))?;
    }
    // _WINDOWS = os.name == 'nt'
    let os_name = attr(vm, os, "name")?;
    let windows = equals(vm, os_name, "nt")?;
    bind(vm, namespace, "_WINDOWS", windows)?;
    // posix = nt = None; if os.name == 'posix': import posix; elif _WINDOWS: import nt
    bind(vm, namespace, "posix", Value::NONE)?;
    bind(vm, namespace, "nt", Value::NONE)?;
    let is_posix = equals(vm, os_name, "posix")?;
    if number::truthy(&mut vm.rt, is_posix)? {
        let posix = import(vm, "posix")?;
        bind(vm, namespace, "posix", posix)?;
    } else if number::truthy(&mut vm.rt, windows)? {
        let nt = import(vm, "nt")?;
        bind(vm, namespace, "nt", nt)?;
    }
    // if sys.platform == 'win32': import _winapi / else: _winapi = None
    let platform = attr(vm, sys, "platform")?;
    let win32 = equals(vm, platform, "win32")?;
    let winapi = if number::truthy(&mut vm.rt, win32)? { import(vm, "_winapi")? } else { Value::NONE };
    bind(vm, namespace, "_winapi", winapi)?;
    // COPY_BUFSIZE = 1024 * 1024 if _WINDOWS else 256 * 1024
    let size = if number::truthy(&mut vm.rt, windows)? { 1024 * 1024 } else { 256 * 1024 };
    bind(vm, namespace, "COPY_BUFSIZE", Value::int(size).expect("a small int"))?;
    // _USE_CP_SENDFILE = (hasattr(os, "sendfile")
    //                     and sys.platform.startswith(("linux", "android", "sunos")))
    let sendfile = if has_attr(vm, os, "sendfile")? {
        let prefixes = with_texts(vm, &["linux", "android", "sunos"], |vm, prefixes| {
            tuple::from_slice(&mut vm.rt, prefixes)
        })?;
        call_method(vm, platform, "startswith", &[prefixes])?
    } else {
        Value::FALSE
    };
    bind(vm, namespace, "_USE_CP_SENDFILE", sendfile)?;
    let copy_file_range = has_attr(vm, os, "copy_file_range")?;
    bind(vm, namespace, "_USE_CP_COPY_FILE_RANGE", Value::from_bool(copy_file_range))?;
    // _HAS_FCOPYFILE = posix and hasattr(posix, "_fcopyfile")
    let posix = lookup(vm, namespace, "posix")?.unwrap_or(Value::NONE);
    let fcopyfile = if number::truthy(&mut vm.rt, posix)? {
        Value::from_bool(has_attr(vm, posix, "_fcopyfile")?)
    } else {
        posix
    };
    bind(vm, namespace, "_HAS_FCOPYFILE", fcopyfile)?;
    let pathext = string::from_str(&mut vm.rt, ".COM;.EXE;.BAT;.CMD;.VBS;.JS;.WS;.MSC")?;
    bind(vm, namespace, "_WIN_DEFAULT_PATHEXT", pathext)?;
    let all = str_list(vm, &ALL)?;
    extend_strs(vm, all, &["SameFileError"])?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    // Every function and class, at its upstream line; the source's `if` statements choose
    // `_copyxattr` and `_rmtree_islink`.
    members::instantiate(vm, target, &members::SHUTIL_)?;
    // _use_fd_functions = ({os.open, os.stat, os.unlink, os.rmdir} <=
    //                      os.supports_dir_fd and
    //                      os.scandir in os.supports_fd and
    //                      os.stat in os.supports_follow_symlinks)
    let use_fd_functions = use_fd_functions(vm, os)?;
    bind(vm, namespace, "_use_fd_functions", use_fd_functions)?;
    // _rmtree_impl = _rmtree_safe_fd if _use_fd_functions else _rmtree_unsafe
    let chosen = if number::truthy(&mut vm.rt, use_fd_functions)? { "_rmtree_safe_fd" } else { "_rmtree_unsafe" };
    let implementation = resolve(vm, target.namespace, chosen)?;
    bind(vm, namespace, "_rmtree_impl", implementation)?;
    // rmtree.avoids_symlink_attacks = _use_fd_functions
    let rmtree = resolve(vm, target.namespace, "rmtree")?;
    set_attr(vm, rmtree, "avoids_symlink_attacks", use_fd_functions)?;
    // _make_tarball.supports_root_dir = True; _make_zipfile.supports_root_dir = True
    let make_tarball = resolve(vm, target.namespace, "_make_tarball")?;
    set_attr(vm, make_tarball, "supports_root_dir", Value::TRUE)?;
    let make_zipfile = resolve(vm, target.namespace, "_make_zipfile")?;
    set_attr(vm, make_zipfile, "supports_root_dir", Value::TRUE)?;
    archive_formats(vm, target, make_tarball, make_zipfile)?;
    unpack_formats(vm, target)?;
    disk_usage(vm, target, os)
}

/// `_ARCHIVE_FORMATS`: `tar`, then each format whose flag is set, in the source's order.
fn archive_formats(vm: &mut VmThread, target: &PortModule<'_>, make_tarball: Value, make_zipfile: Value) -> PyResult<()> {
    let formats = dict::new(&mut vm.rt)?;
    let entries = Gc::<dict::Dict>::exact(formats).expect("a new dict");
    // 'tar': (_make_tarball, [('compress', None)], "uncompressed tar file")
    let entry = archive_entry(vm, make_tarball, Some(None), "uncompressed tar file")?;
    set_item(vm, entries, "tar", entry)?;
    bind(vm, target.namespace, "_ARCHIVE_FORMATS", formats)?;
    for (flag, name, compress, description) in ARCHIVE_FORMATS {
        if !flag_set(vm, target, flag)? {
            continue;
        }
        let entry = match compress {
            Some(compress) => archive_entry(vm, make_tarball, Some(Some(compress)), description)?,
            None => archive_entry(vm, make_zipfile, None, description)?,
        };
        set_item(vm, entries, name, entry)?;
    }
    Ok(())
}

/// `(function, [('compress', compress)], description)`, or `(function, [], description)`
/// for `None`.
fn archive_entry(vm: &mut VmThread, function: Value, compress: Option<Option<&str>>, description: &str) -> PyResult<Value> {
    let options = match compress {
        Some(compress) => {
            let key = string::from_str(&mut vm.rt, "compress")?;
            let value = match compress {
                Some(text) => string::from_str(&mut vm.rt, text)?,
                None => Value::NONE,
            };
            let pair = tuple::from_slice(&mut vm.rt, &[key, value])?;
            list::from_slice(&mut vm.rt, &[pair])?
        }
        None => list::from_slice(&mut vm.rt, &[])?,
    };
    let description = string::from_str(&mut vm.rt, description)?;
    tuple::from_slice(&mut vm.rt, &[function, options, description])
}

/// `_UNPACK_FORMATS`: `tar` and `zip`, then each format whose flag is set.
fn unpack_formats(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let unpack_tarfile = resolve(vm, target.namespace, "_unpack_tarfile")?;
    let unpack_zipfile = resolve(vm, target.namespace, "_unpack_zipfile")?;
    let formats = dict::new(&mut vm.rt)?;
    let entries = Gc::<dict::Dict>::exact(formats).expect("a new dict");
    // 'tar': (['.tar'], _unpack_tarfile, [], "uncompressed tar file"),
    // 'zip': (['.zip'], _unpack_zipfile, [], "ZIP file"),
    let entry = unpack_entry(vm, &[".tar"], unpack_tarfile, "uncompressed tar file")?;
    set_item(vm, entries, "tar", entry)?;
    let entry = unpack_entry(vm, &[".zip"], unpack_zipfile, "ZIP file")?;
    set_item(vm, entries, "zip", entry)?;
    bind(vm, target.namespace, "_UNPACK_FORMATS", formats)?;
    for (flag, name, extensions, description) in UNPACK_FORMATS {
        if flag_set(vm, target, flag)? {
            let entry = unpack_entry(vm, extensions, unpack_tarfile, description)?;
            set_item(vm, entries, name, entry)?;
        }
    }
    Ok(())
}

/// `([extensions...], function, [], description)`.
fn unpack_entry(vm: &mut VmThread, extensions: &[&str], function: Value, description: &str) -> PyResult<Value> {
    let extensions = str_list(vm, extensions)?.value(&vm.rt);
    let options = list::from_slice(&mut vm.rt, &[])?;
    let description = string::from_str(&mut vm.rt, description)?;
    tuple::from_slice(&mut vm.rt, &[extensions, function, options, description])
}

/// The `if hasattr(os, 'statvfs'):` block: `__all__.append('disk_usage')` and
/// `_ntuple_diskusage` with its field docs; `disk_usage` itself is a member. Without
/// `statvfs` (never on a POSIX system) the module has neither, as the source leaves it.
fn disk_usage(vm: &mut VmThread, target: &PortModule<'_>, os: Value) -> PyResult<()> {
    let namespace = target.namespace;
    if !has_attr(vm, os, "statvfs")? {
        super::port::take(vm, namespace, "disk_usage")?;
        super::port::take(vm, namespace, "_ntuple_diskusage")?;
        return Ok(());
    }
    let all = resolve(vm, target.namespace, "__all__")?;
    let name = string::from_str(&mut vm.rt, "disk_usage")?;
    call_method(vm, all, "append", &[name])?;
    // _ntuple_diskusage = collections.namedtuple('usage', 'total used free'); the source's
    // call finds its module from the calling frame, which here is not the module's: name it.
    let collections = resolve(vm, target.namespace, "collections")?;
    let namedtuple = attr(vm, collections, "namedtuple")?;
    let usage = with_texts(vm, &["usage", "total used free", "shutil"], |vm, args| {
        let module = objects::intern::intern_static(&mut vm.rt, "module")?;
        let kwnames = tuple::from_slice(&mut vm.rt, &[module])?;
        objects::call::call(&mut vm.rt, namedtuple, args, kwnames)
    })?;
    bind(vm, namespace, "_ntuple_diskusage", usage)?;
    for (field, doc) in [
        ("total", "Total space in bytes"),
        ("used", "Used space in bytes"),
        ("free", "Free space in bytes"),
    ] {
        let descriptor = attr(vm, usage, field)?;
        let doc = string::from_str(&mut vm.rt, doc)?;
        set_attr(vm, descriptor, "__doc__", doc)?;
    }
    Ok(())
}

/// Whether the source's `import` of `modules` (the last one is the module it binds) would
/// succeed: the module itself already imported settles it; a module blocked with `None` in
/// `sys.modules` fails the import; otherwise it succeeds when this interpreter provides the
/// native module `native` (the source files are the pinned library's, which the port
/// replaces only when the process imports that library).
fn importable(vm: &mut VmThread, sys: Value, modules: &[&str], native: &str) -> PyResult<bool> {
    let loaded = attr(vm, sys, "modules")?;
    let loaded = Gc::<dict::Dict>::downcast(loaded);
    let entry = |vm: &mut VmThread, name: &str| -> PyResult<Option<Value>> {
        let Some(loaded) = loaded else { return Ok(None) };
        let key = string::from_str(&mut vm.rt, name)?;
        dict::lookup(&mut vm.rt, loaded, key)
    };
    let last = modules.last().copied().unwrap_or(native);
    if let Some(module) = entry(vm, last)? {
        return Ok(!module.is_none());
    }
    for &name in modules.iter().chain([&native]) {
        if entry(vm, name)?.is_some_and(Value::is_none) {
            return Ok(false);
        }
    }
    Ok(vm.native_initializer(native).is_some())
}

/// `{os.open, os.stat, os.unlink, os.rmdir} <= os.supports_dir_fd and os.scandir in
/// os.supports_fd and os.stat in os.supports_follow_symlinks`, with `and`'s value.
fn use_fd_functions(vm: &mut VmThread, os: Value) -> PyResult<Value> {
    let functions = objects::set::new(&mut vm.rt)?;
    for name in ["open", "stat", "unlink", "rmdir"] {
        let function = attr(vm, os, name)?;
        objects::set::add_any(&mut vm.rt, functions, function)?;
    }
    let dir_fd = attr(vm, os, "supports_dir_fd")?;
    let subset = objects::compare::rich_compare(&mut vm.rt, functions, dir_fd, RichOp::Le)?;
    if !number::truthy(&mut vm.rt, subset)? {
        return Ok(subset);
    }
    let scandir = attr(vm, os, "scandir")?;
    let supports_fd = attr(vm, os, "supports_fd")?;
    if !objects::container::contains(&mut vm.rt, supports_fd, scandir)? {
        return Ok(Value::FALSE);
    }
    let stat = attr(vm, os, "stat")?;
    let follow = attr(vm, os, "supports_follow_symlinks")?;
    Ok(Value::from_bool(objects::container::contains(&mut vm.rt, follow, stat)?))
}

/// Whether the flag `name` the port bound is true.
fn flag_set(vm: &mut VmThread, target: &PortModule<'_>, name: &'static str) -> PyResult<bool> {
    let value = resolve(vm, target.namespace, name)?;
    number::truthy(&mut vm.rt, value)
}

/// `entries[key] = value` for a string key.
fn set_item(vm: &mut VmThread, entries: Gc<dict::Dict>, key: &str, value: Value) -> PyResult<()> {
    let key = string::from_str(&mut vm.rt, key)?;
    dict::setitem(&mut vm.rt, entries, key, value)
}
