//! `posixpath` (`os.path`), ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.4; ADR 0217).
//!
//! The constants, the imports, `from genericpath import *`, `__all__` and the module-level
//! assignments are bound in Rust; `splitroot` and `normpath` are `posix`'s
//! `_path_splitroot_ex` and `_path_normpath`, which x2's `posix` always defines (the source's
//! fallback definitions are for a `posix` without them). Every other function is the source's,
//! in `posixpath_/members.py`.

use objects::{PyResult, string};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, import, lookup, members, reserve, star, str_list};

/// The `posixpath` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "posixpath",
    doc: Some("Common operations on Posix pathnames.\n\nInstead of importing this module directly, import os and refer to\nthis module as os.path.  The \"os.path\" name is an alias for this\nmodule on Posix systems; on other systems (e.g. Windows),\nos.path provides the same operations in a manner specific to that\nplatform, and is an alias to another module (e.g. ntpath).\n\nSome of this can actually be useful on non-Posix systems too, e.g.\nfor manipulation of the pathname component of URLs.\n"),
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 53] = [
    "curdir",
    "pardir",
    "extsep",
    "sep",
    "pathsep",
    "defpath",
    "altsep",
    "devnull",
    "errno",
    "os",
    "sys",
    "stat",
    "genericpath",
    "commonprefix",
    "exists",
    "getatime",
    "getctime",
    "getmtime",
    "getsize",
    "isdevdrive",
    "isdir",
    "isfile",
    "isjunction",
    "islink",
    "lexists",
    "samefile",
    "sameopenfile",
    "samestat",
    "ALL_BUT_LAST",
    "ALLOW_MISSING",
    "__all__",
    "_get_sep",
    "normcase",
    "isabs",
    "join",
    "split",
    "splitext",
    "splitdrive",
    "splitroot",
    "basename",
    "dirname",
    "ismount",
    "expanduser",
    "_varpattern",
    "_varsub",
    "_varsubb",
    "expandvars",
    "normpath",
    "abspath",
    "realpath",
    "supports_unicode_filenames",
    "relpath",
    "commonpath",
];

/// `__all__`.
const ALL: [&str; 43] = [
    "normcase",
    "isabs",
    "join",
    "splitdrive",
    "splitroot",
    "split",
    "splitext",
    "basename",
    "dirname",
    "commonprefix",
    "getsize",
    "getmtime",
    "getatime",
    "getctime",
    "islink",
    "exists",
    "lexists",
    "isdir",
    "isfile",
    "ismount",
    "expanduser",
    "expandvars",
    "normpath",
    "abspath",
    "samefile",
    "sameopenfile",
    "samestat",
    "curdir",
    "pardir",
    "sep",
    "pathsep",
    "defpath",
    "altsep",
    "extsep",
    "devnull",
    "realpath",
    "supports_unicode_filenames",
    "relpath",
    "commonpath",
    "isjunction",
    "isdevdrive",
    "ALL_BUT_LAST",
    "ALLOW_MISSING",
];

/// The string constants at the top of the source.
const CONSTANTS: [(&str, &str); 7] = [
    ("curdir", "."),
    ("pardir", ".."),
    ("extsep", "."),
    ("sep", "/"),
    ("pathsep", ":"),
    ("defpath", "/bin:/usr/bin"),
    ("devnull", "/dev/null"),
];

/// Builds `posixpath` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    for (name, text) in CONSTANTS {
        let value = string::from_str(&mut vm.rt, text)?;
        bind(vm, namespace, name, value)?;
    }
    // altsep = None (reserved as None)
    for name in ["errno", "os", "sys", "stat", "genericpath"] {
        let module = import(vm, name)?;
        bind(vm, namespace, name, module)?;
    }
    let genericpath = lookup(vm, namespace, "genericpath")?.expect("bound above");
    star(vm, namespace, genericpath)?;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    members::instantiate(vm, target, &members::POSIXPATH_)?;
    // splitext.__doc__ = genericpath._splitext.__doc__
    let splitext = lookup(vm, namespace, "splitext")?.expect("a member");
    let helper = attr(vm, genericpath, "_splitext")?;
    let doc = attr(vm, helper, "__doc__")?;
    let key = objects::intern::intern_static(&mut vm.rt, "__doc__")?;
    objects::attribute::setattr(&mut vm.rt, splitext, key, doc)?;
    // from posix import _path_splitroot_ex as splitroot; from posix import _path_normpath as normpath
    let posix = import(vm, "posix")?;
    let splitroot = attr(vm, posix, "_path_splitroot_ex")?;
    bind(vm, namespace, "splitroot", splitroot)?;
    let pattern = string::from_str(&mut vm.rt, r"\$(\w+|\{[^}]*\}?)")?;
    bind(vm, namespace, "_varpattern", pattern)?;
    bind(vm, namespace, "_varsub", Value::NONE)?;
    bind(vm, namespace, "_varsubb", Value::NONE)?;
    let normpath = attr(vm, posix, "_path_normpath")?;
    bind(vm, namespace, "normpath", normpath)?;
    // supports_unicode_filenames = (sys.platform == 'darwin')
    let sys = lookup(vm, namespace, "sys")?.expect("bound above");
    let platform = attr(vm, sys, "platform")?;
    let darwin = string::from_str(&mut vm.rt, "darwin")?;
    let darwin = objects::compare::eq(&mut vm.rt, platform, darwin)?;
    bind(vm, namespace, "supports_unicode_filenames", if darwin { Value::TRUE } else { Value::FALSE })
}
