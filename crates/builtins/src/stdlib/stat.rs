//! Platform file mode constants and predicates used by Python's unchanged `stat.py`.

use abi::Value;
use objects::{Exc, MethodDef, NativeFn, PyResult, Rt, int, number, string};
use vm::VmThread;

/// Creates the native `_stat` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_stat")?;
    let doc = string::from_str(
        &mut vm.rt,
        "S_IFMT_: file type bits\nS_IFDIR: directory\nS_IFCHR: character device\nS_IFBLK: block device\nS_IFREG: regular file\nS_IFIFO: fifo (named pipe)\nS_IFLNK: symbolic link\nS_IFSOCK: socket file\nS_IFDOOR: door\nS_IFPORT: event port\nS_IFWHT: whiteout\n\nS_ISUID: set UID bit\nS_ISGID: set GID bit\nS_ENFMT: file locking enforcement\nS_ISVTX: sticky bit\nS_IREAD: Unix V7 synonym for S_IRUSR\nS_IWRITE: Unix V7 synonym for S_IWUSR\nS_IEXEC: Unix V7 synonym for S_IXUSR\nS_IRWXU: mask for owner permissions\nS_IRUSR: read by owner\nS_IWUSR: write by owner\nS_IXUSR: execute by owner\nS_IRWXG: mask for group permissions\nS_IRGRP: read by group\nS_IWGRP: write by group\nS_IXGRP: execute by group\nS_IRWXO: mask for others (not in group) permissions\nS_IROTH: read by others\nS_IWOTH: write by others\nS_IXOTH: execute by others\n\nUF_SETTABLE: mask of owner changeable flags\nUF_NODUMP: do not dump file\nUF_IMMUTABLE: file may not be changed\nUF_APPEND: file may only be appended to\nUF_OPAQUE: directory is opaque when viewed through a union stack\nUF_NOUNLINK: file may not be renamed or deleted\nUF_COMPRESSED: macOS: file is hfs-compressed\nUF_TRACKED: used for dealing with document IDs\nUF_DATAVAULT: entitlement required for reading and writing\nUF_HIDDEN: macOS: file should not be displayed\nSF_SETTABLE: mask of super user changeable flags\nSF_ARCHIVED: file may be archived\nSF_IMMUTABLE: file may not be changed\nSF_APPEND: file may only be appended to\nSF_RESTRICTED: entitlement required for writing\nSF_NOUNLINK: file may not be renamed or deleted\nSF_SNAPSHOT: file is a snapshot file\nSF_FIRMLINK: file is a firmlink\nSF_DATALESS: file is a dataless object\n\nOn macOS:\nSF_SUPPORTED: mask of super user supported flags\nSF_SYNTHETIC: mask of read-only synthetic flags\n\nST_MODE\nST_INO\nST_DEV\nST_NLINK\nST_UID\nST_GID\nST_SIZE\nST_ATIME\nST_MTIME\nST_CTIME\n\nFILE_ATTRIBUTE_*: Windows file attribute constants\n                   (only present on Windows)\n",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for &(name, number) in CONSTANTS {
        let value = int::from_i64(&mut vm.rt, number)?;
        crate::module::add(vm, module, name, value)?;
    }
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(module)
}

// CPython converts through unsigned long, then checks the native mode_t width:
// 16 bits on Darwin and 32 bits on Linux.
fn mode(rt: &mut Rt, value: Value) -> PyResult<libc::mode_t> {
    let value = number::index(rt, value)?;
    if let Some(number) = int::to_i64(value) {
        if number < 0 {
            return Err(rt.raise(
                Exc::OverflowError,
                "can't convert negative value to unsigned int",
            ));
        }
        return libc::mode_t::try_from(number)
            .map_err(|_| rt.raise(Exc::OverflowError, "mode out of range"));
    }
    let message = int::with_big(value, |number| {
        if number.sign() == num_bigint::Sign::Minus {
            "can't convert negative value to unsigned int"
        } else if number.bits() > 64 {
            "Python int too large to convert to C unsigned long"
        } else {
            "mode out of range"
        }
    });
    Err(rt.raise(Exc::OverflowError, message))
}

fn ifmt(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let value = mode(rt, value)?;
    int::from_i64(rt, i64::from(value & libc::S_IFMT))
}

fn imode(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let value = mode(rt, value)?;
    int::from_i64(rt, i64::from(value & 0o7777))
}

macro_rules! predicate {
    ($name:ident, $kind:expr) => {
        fn $name(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
            let value = mode(rt, value)?;
            Ok(Value::from_bool(
                $kind != 0 && value & libc::S_IFMT == $kind,
            ))
        }
    };
}
// libc does not expose Darwin's S_IFWHT; CPython falls back to zero elsewhere.
#[cfg(target_os = "macos")]
const S_IFWHT: libc::mode_t = 0o160000;
#[cfg(not(target_os = "macos"))]
const S_IFWHT: libc::mode_t = 0;

predicate!(isdir, libc::S_IFDIR);
predicate!(ischr, libc::S_IFCHR);
predicate!(isblk, libc::S_IFBLK);
predicate!(isreg, libc::S_IFREG);
predicate!(isfifo, libc::S_IFIFO);
predicate!(islnk, libc::S_IFLNK);
predicate!(issock, libc::S_IFSOCK);
predicate!(iswht, S_IFWHT);

fn never(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    mode(rt, value)?;
    Ok(Value::FALSE)
}

fn filemode(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let mode = mode(rt, value)?;
    let mut text = *b"----------";
    text[0] = match mode & 0o170000 {
        0o040000 => b'd',
        0o020000 => b'c',
        0o060000 => b'b',
        0o100000 => b'-',
        0o010000 => b'p',
        0o120000 => b'l',
        0o140000 => b's',
        #[cfg(target_os = "macos")]
        0o160000 => b'w',
        _ => b'?',
    };
    for (index, bit, character) in [
        (1, 0o400, b'r'),
        (2, 0o200, b'w'),
        (3, 0o100, b'x'),
        (4, 0o040, b'r'),
        (5, 0o020, b'w'),
        (6, 0o010, b'x'),
        (7, 0o004, b'r'),
        (8, 0o002, b'w'),
        (9, 0o001, b'x'),
    ] {
        if mode & bit != 0 {
            text[index] = character;
        }
    }
    for (index, special, execute, lower, upper) in [
        (3, 0o4000, 0o100, b's', b'S'),
        (6, 0o2000, 0o010, b's', b'S'),
        (9, 0o1000, 0o001, b't', b'T'),
    ] {
        if mode & special != 0 {
            text[index] = if mode & execute != 0 { lower } else { upper };
        }
    }
    string::from_str(rt, core::str::from_utf8(&text).expect("ASCII mode"))
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("S_ISDIR", NativeFn::OneArg(isdir))
        .with_doc("S_ISDIR(mode) -> bool\n\nReturn True if mode is from a directory."),
    MethodDef::method("S_ISCHR", NativeFn::OneArg(ischr)).with_doc(
        "S_ISCHR(mode) -> bool\n\nReturn True if mode is from a character special device file.",
    ),
    MethodDef::method("S_ISBLK", NativeFn::OneArg(isblk)).with_doc(
        "S_ISBLK(mode) -> bool\n\nReturn True if mode is from a block special device file.",
    ),
    MethodDef::method("S_ISREG", NativeFn::OneArg(isreg))
        .with_doc("S_ISREG(mode) -> bool\n\nReturn True if mode is from a regular file."),
    MethodDef::method("S_ISFIFO", NativeFn::OneArg(isfifo))
        .with_doc("S_ISFIFO(mode) -> bool\n\nReturn True if mode is from a FIFO (named pipe)."),
    MethodDef::method("S_ISLNK", NativeFn::OneArg(islnk))
        .with_doc("S_ISLNK(mode) -> bool\n\nReturn True if mode is from a symbolic link."),
    MethodDef::method("S_ISSOCK", NativeFn::OneArg(issock))
        .with_doc("S_ISSOCK(mode) -> bool\n\nReturn True if mode is from a socket."),
    MethodDef::method("S_ISDOOR", NativeFn::OneArg(never))
        .with_doc("S_ISDOOR(mode) -> bool\n\nReturn True if mode is from a door."),
    MethodDef::method("S_ISPORT", NativeFn::OneArg(never))
        .with_doc("S_ISPORT(mode) -> bool\n\nReturn True if mode is from an event port."),
    MethodDef::method("S_ISWHT", NativeFn::OneArg(iswht))
        .with_doc("S_ISWHT(mode) -> bool\n\nReturn True if mode is from a whiteout."),
    MethodDef::method("S_IMODE", NativeFn::OneArg(imode))
        .with_doc("Return the portion of the file's mode that can be set by os.chmod()."),
    MethodDef::method("S_IFMT", NativeFn::OneArg(ifmt))
        .with_doc("Return the portion of the file's mode that describes the file type."),
    MethodDef::method("filemode", NativeFn::OneArg(filemode))
        .with_doc("Convert a file's mode to a string of the form '-rwxrwxrwx'"),
];

static CONSTANTS: &[(&str, i64)] = &[
    ("SF_APPEND", 262144),
    ("SF_ARCHIVED", 65536),
    ("SF_DATALESS", 1073741824),
    ("SF_FIRMLINK", 8388608),
    ("SF_IMMUTABLE", 131072),
    ("SF_NOUNLINK", 1048576),
    #[cfg(target_os = "macos")]
    ("SF_SETTABLE", libc::SF_SETTABLE as i64),
    #[cfg(not(target_os = "macos"))]
    ("SF_SETTABLE", 0xffff0000),
    ("SF_SNAPSHOT", 2097152),
    // CPython normalizes these Darwin flags even with older SDK headers.
    #[cfg(target_os = "macos")]
    ("SF_SUPPORTED", 0x009f0000),
    #[cfg(target_os = "macos")]
    ("SF_SYNTHETIC", 0xc0000000),
    ("ST_ATIME", 7),
    ("ST_CTIME", 9),
    ("ST_DEV", 2),
    ("ST_GID", 5),
    ("ST_INO", 1),
    ("ST_MODE", 0),
    ("ST_MTIME", 8),
    ("ST_NLINK", 3),
    ("ST_SIZE", 6),
    ("ST_UID", 4),
    ("S_ENFMT", libc::S_ISGID as i64),
    ("S_IEXEC", libc::S_IXUSR as i64),
    ("S_IFBLK", libc::S_IFBLK as i64),
    ("S_IFCHR", libc::S_IFCHR as i64),
    ("S_IFDIR", libc::S_IFDIR as i64),
    ("S_IFDOOR", 0),
    ("S_IFIFO", libc::S_IFIFO as i64),
    ("S_IFLNK", libc::S_IFLNK as i64),
    ("S_IFPORT", 0),
    ("S_IFREG", libc::S_IFREG as i64),
    ("S_IFSOCK", libc::S_IFSOCK as i64),
    ("S_IFWHT", S_IFWHT as i64),
    ("S_IREAD", libc::S_IRUSR as i64),
    ("S_IRGRP", libc::S_IRGRP as i64),
    ("S_IROTH", libc::S_IROTH as i64),
    ("S_IRUSR", libc::S_IRUSR as i64),
    ("S_IRWXG", libc::S_IRWXG as i64),
    ("S_IRWXO", libc::S_IRWXO as i64),
    ("S_IRWXU", libc::S_IRWXU as i64),
    ("S_ISGID", libc::S_ISGID as i64),
    ("S_ISUID", libc::S_ISUID as i64),
    ("S_ISVTX", libc::S_ISVTX as i64),
    ("S_IWGRP", libc::S_IWGRP as i64),
    ("S_IWOTH", libc::S_IWOTH as i64),
    ("S_IWRITE", libc::S_IWUSR as i64),
    ("S_IWUSR", libc::S_IWUSR as i64),
    ("S_IXGRP", libc::S_IXGRP as i64),
    ("S_IXOTH", libc::S_IXOTH as i64),
    ("S_IXUSR", libc::S_IXUSR as i64),
    ("UF_APPEND", 4),
    ("UF_COMPRESSED", 32),
    ("UF_DATAVAULT", 128),
    ("UF_HIDDEN", 32768),
    ("UF_IMMUTABLE", 2),
    ("UF_NODUMP", 1),
    ("UF_NOUNLINK", 16),
    ("UF_OPAQUE", 8),
    ("UF_SETTABLE", 65535),
    ("UF_TRACKED", 64),
];
