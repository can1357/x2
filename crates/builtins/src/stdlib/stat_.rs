//! `stat`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.4; ADR 0217).
//!
//! The source defines its constants and functions in Python and then replaces them with the
//! native `_stat`'s (`from _stat import *`), which defines every function and every constant
//! but `SF_RESTRICTED` and the Windows `FILE_ATTRIBUTE_*` values. The port binds each name at
//! the position the source's definition gives it, the values that survive from the source
//! (those constants and `_filemode_table`) and then `_stat`'s names; no Python runs.

use objects::{PyResult, string, tuple};
use vm::VmThread;
use vm::import::{LibraryPort, PortModule};

use super::port::{bind, import, reserve, star};

/// The `stat` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "stat",
    doc: Some("Constants/functions for interpreting results of os.stat() and os.lstat().\n\nSuggested usage: from stat import *\n"),
    imports: &[],
    natives: &["_stat"],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 101] = [
    "ST_MODE",
    "ST_INO",
    "ST_DEV",
    "ST_NLINK",
    "ST_UID",
    "ST_GID",
    "ST_SIZE",
    "ST_ATIME",
    "ST_MTIME",
    "ST_CTIME",
    "S_IMODE",
    "S_IFMT",
    "S_IFDIR",
    "S_IFCHR",
    "S_IFBLK",
    "S_IFREG",
    "S_IFIFO",
    "S_IFLNK",
    "S_IFSOCK",
    "S_IFDOOR",
    "S_IFPORT",
    "S_IFWHT",
    "S_ISDIR",
    "S_ISCHR",
    "S_ISBLK",
    "S_ISREG",
    "S_ISFIFO",
    "S_ISLNK",
    "S_ISSOCK",
    "S_ISDOOR",
    "S_ISPORT",
    "S_ISWHT",
    "S_ISUID",
    "S_ISGID",
    "S_ENFMT",
    "S_ISVTX",
    "S_IREAD",
    "S_IWRITE",
    "S_IEXEC",
    "S_IRWXU",
    "S_IRUSR",
    "S_IWUSR",
    "S_IXUSR",
    "S_IRWXG",
    "S_IRGRP",
    "S_IWGRP",
    "S_IXGRP",
    "S_IRWXO",
    "S_IROTH",
    "S_IWOTH",
    "S_IXOTH",
    "UF_SETTABLE",
    "UF_NODUMP",
    "UF_IMMUTABLE",
    "UF_APPEND",
    "UF_OPAQUE",
    "UF_NOUNLINK",
    "UF_COMPRESSED",
    "UF_TRACKED",
    "UF_DATAVAULT",
    "UF_HIDDEN",
    "SF_SETTABLE",
    "SF_ARCHIVED",
    "SF_IMMUTABLE",
    "SF_APPEND",
    "SF_RESTRICTED",
    "SF_NOUNLINK",
    "SF_SNAPSHOT",
    "SF_FIRMLINK",
    "SF_DATALESS",
    "_filemode_table",
    "filemode",
    "FILE_ATTRIBUTE_ARCHIVE",
    "FILE_ATTRIBUTE_COMPRESSED",
    "FILE_ATTRIBUTE_DEVICE",
    "FILE_ATTRIBUTE_DIRECTORY",
    "FILE_ATTRIBUTE_ENCRYPTED",
    "FILE_ATTRIBUTE_HIDDEN",
    "FILE_ATTRIBUTE_INTEGRITY_STREAM",
    "FILE_ATTRIBUTE_NORMAL",
    "FILE_ATTRIBUTE_NOT_CONTENT_INDEXED",
    "FILE_ATTRIBUTE_NO_SCRUB_DATA",
    "FILE_ATTRIBUTE_OFFLINE",
    "FILE_ATTRIBUTE_READONLY",
    "FILE_ATTRIBUTE_REPARSE_POINT",
    "FILE_ATTRIBUTE_SPARSE_FILE",
    "FILE_ATTRIBUTE_SYSTEM",
    "FILE_ATTRIBUTE_TEMPORARY",
    "FILE_ATTRIBUTE_VIRTUAL",
    "STATX_ATTR_COMPRESSED",
    "STATX_ATTR_IMMUTABLE",
    "STATX_ATTR_APPEND",
    "STATX_ATTR_NODUMP",
    "STATX_ATTR_ENCRYPTED",
    "STATX_ATTR_AUTOMOUNT",
    "STATX_ATTR_MOUNT_ROOT",
    "STATX_ATTR_VERITY",
    "STATX_ATTR_DAX",
    "STATX_ATTR_WRITE_ATOMIC",
    "SF_SUPPORTED",
    "SF_SYNTHETIC",
];

/// The source's constants `_stat` does not define.
const CONSTANTS: [(&str, i64); 28] = [
    ("SF_RESTRICTED", 524288),
    ("FILE_ATTRIBUTE_ARCHIVE", 32),
    ("FILE_ATTRIBUTE_COMPRESSED", 2048),
    ("FILE_ATTRIBUTE_DEVICE", 64),
    ("FILE_ATTRIBUTE_DIRECTORY", 16),
    ("FILE_ATTRIBUTE_ENCRYPTED", 16384),
    ("FILE_ATTRIBUTE_HIDDEN", 2),
    ("FILE_ATTRIBUTE_INTEGRITY_STREAM", 32768),
    ("FILE_ATTRIBUTE_NORMAL", 128),
    ("FILE_ATTRIBUTE_NOT_CONTENT_INDEXED", 8192),
    ("FILE_ATTRIBUTE_NO_SCRUB_DATA", 131072),
    ("FILE_ATTRIBUTE_OFFLINE", 4096),
    ("FILE_ATTRIBUTE_READONLY", 1),
    ("FILE_ATTRIBUTE_REPARSE_POINT", 1024),
    ("FILE_ATTRIBUTE_SPARSE_FILE", 512),
    ("FILE_ATTRIBUTE_SYSTEM", 4),
    ("FILE_ATTRIBUTE_TEMPORARY", 256),
    ("FILE_ATTRIBUTE_VIRTUAL", 65536),
    ("STATX_ATTR_COMPRESSED", 4),
    ("STATX_ATTR_IMMUTABLE", 16),
    ("STATX_ATTR_APPEND", 32),
    ("STATX_ATTR_NODUMP", 64),
    ("STATX_ATTR_ENCRYPTED", 2048),
    ("STATX_ATTR_AUTOMOUNT", 4096),
    ("STATX_ATTR_MOUNT_ROOT", 8192),
    ("STATX_ATTR_VERITY", 1048576),
    ("STATX_ATTR_DAX", 2097152),
    ("STATX_ATTR_WRITE_ATOMIC", 4194304),
];

/// `_filemode_table`: per permission position, the `(bit, character)` pairs `filemode` tries.
const FILEMODE_TABLE: [&[(i64, &str)]; 10] = [
    &[(40960, "l"), (49152, "s"), (32768, "-"), (24576, "b"), (16384, "d"), (8192, "c"), (4096, "p")],
    &[(256, "r")],
    &[(128, "w")],
    &[(2112, "s"), (2048, "S"), (64, "x")],
    &[(32, "r")],
    &[(16, "w")],
    &[(1032, "s"), (1024, "S"), (8, "x")],
    &[(4, "r")],
    &[(2, "w")],
    &[(513, "t"), (512, "T"), (1, "x")],
];

/// Builds `stat` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    for (name, value) in CONSTANTS {
        let value = objects::int::from_i64(&mut vm.rt, value)?;
        bind(vm, namespace, name, value)?;
    }
    let mut rows = Vec::with_capacity(FILEMODE_TABLE.len());
    for row in FILEMODE_TABLE {
        let mut pairs = Vec::with_capacity(row.len());
        for &(bit, character) in row {
            let bit = objects::int::from_i64(&mut vm.rt, bit)?;
            let character = string::from_str(&mut vm.rt, character)?;
            pairs.push(tuple::from_slice(&mut vm.rt, &[bit, character])?);
        }
        rows.push(tuple::from_slice(&mut vm.rt, &pairs)?);
    }
    let table = tuple::from_slice(&mut vm.rt, &rows)?;
    bind(vm, namespace, "_filemode_table", table)?;
    // from _stat import *
    let native = import(vm, "_stat")?;
    star(vm, namespace, native)
}
