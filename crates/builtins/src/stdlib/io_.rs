//! `io`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.4; ADR 0217).
//!
//! The streams are the native `_io`'s. The source's imports and its ABCs (`IOBase`,
//! `RawIOBase`, `BufferedIOBase`, `TextIOBase` over `_io`'s bases, and the `Reader` and
//! `Writer` protocols) are the members file `io_/members.py`; `__author__`, `__all__`, the
//! `SEEK_*` constants, `GenericAlias` and the registrations of `_io`'s classes run in Rust.

use objects::{PyResult, string};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, builtin, call, import, lookup, members, reserve, str_list};

/// The `io` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "io",
    doc: Some("The io module provides the Python interfaces to stream handling. The\nbuiltin open function is defined in this module.\n\nAt the top of the I/O hierarchy is the abstract base class IOBase. It\ndefines the basic interface to a stream. Note, however, that there is no\nseparation between reading and writing to streams; implementations are\nallowed to raise an OSError if they do not support a given operation.\n\nExtending IOBase is RawIOBase which deals simply with the reading and\nwriting of raw bytes to a stream. FileIO subclasses RawIOBase to provide\nan interface to OS files.\n\nBufferedIOBase deals with buffering on a raw byte stream (RawIOBase). Its\nsubclasses, BufferedWriter, BufferedReader, and BufferedRWPair buffer\nstreams that are readable, writable, and both respectively.\nBufferedRandom provides a buffered interface to random access\nstreams. BytesIO is a simple stream of in-memory bytes.\n\nAnother IOBase subclass, TextIOBase, deals with the encoding and decoding\nof streams into text. TextIOWrapper, which extends it, is a buffered text\ninterface to a buffered raw stream (`BufferedIOBase`). Finally, StringIO\nis an in-memory stream for text.\n\nArgument names are not part of the specification, and only the arguments\nof open() are intended to be used as keyword arguments.\n\ndata:\n\nDEFAULT_BUFFER_SIZE\n\n   An int containing the default buffer size used by the module's buffered\n   I/O classes. open() uses the file's blksize (as obtained by os.stat) if\n   possible.\n"),
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 30] = [
    "__author__",
    "__all__",
    "_io",
    "abc",
    "_check_methods",
    "DEFAULT_BUFFER_SIZE",
    "BlockingIOError",
    "UnsupportedOperation",
    "open",
    "open_code",
    "FileIO",
    "BytesIO",
    "StringIO",
    "BufferedReader",
    "BufferedWriter",
    "BufferedRWPair",
    "BufferedRandom",
    "IncrementalNewlineDecoder",
    "text_encoding",
    "TextIOWrapper",
    "SEEK_SET",
    "SEEK_CUR",
    "SEEK_END",
    "IOBase",
    "RawIOBase",
    "BufferedIOBase",
    "TextIOBase",
    "GenericAlias",
    "Reader",
    "Writer",
];

/// `__all__`.
const ALL: [&str; 24] = [
    "BlockingIOError",
    "open",
    "open_code",
    "IOBase",
    "RawIOBase",
    "FileIO",
    "BytesIO",
    "StringIO",
    "BufferedIOBase",
    "BufferedReader",
    "BufferedWriter",
    "BufferedRWPair",
    "BufferedRandom",
    "TextIOBase",
    "TextIOWrapper",
    "UnsupportedOperation",
    "SEEK_SET",
    "SEEK_CUR",
    "SEEK_END",
    "DEFAULT_BUFFER_SIZE",
    "text_encoding",
    "IncrementalNewlineDecoder",
    "Reader",
    "Writer",
];

/// `__author__`.
const AUTHOR: &str = "Guido van Rossum <guido@python.org>, Mike Verdone <mike.verdone@gmail.com>, Mark Russell <mark.russell@zen.co.uk>, Antoine Pitrou <solipsis@pitrou.net>, Amaury Forgeot d'Arc <amauryfa@gmail.com>, Benjamin Peterson <benjamin@python.org>";

/// The source's registrations of `_io`'s classes, in its order: `(ABC, class)`.
const REGISTER: [(&str, &str); 8] = [
    ("RawIOBase", "FileIO"),
    ("BufferedIOBase", "BytesIO"),
    ("BufferedIOBase", "BufferedReader"),
    ("BufferedIOBase", "BufferedWriter"),
    ("BufferedIOBase", "BufferedRandom"),
    ("BufferedIOBase", "BufferedRWPair"),
    ("TextIOBase", "StringIO"),
    ("TextIOBase", "TextIOWrapper"),
];

/// Builds `io` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    // `_WindowsConsoleIO` (Windows only) follows `TextIOBase` when `_io` has it
    let native = import(vm, "_io")?;
    let key = objects::intern::intern_static(&mut vm.rt, "_WindowsConsoleIO")?;
    let console = objects::attribute::getattr_opt(&mut vm.rt, native, key)?;
    let split = ORDER.iter().position(|name| *name == "TextIOBase").expect("listed") + 1;
    reserve(vm, namespace, &ORDER[..split])?;
    if console.is_some() {
        reserve(vm, namespace, &["_WindowsConsoleIO"])?;
    }
    reserve(vm, namespace, &ORDER[split..])?;
    let author = string::from_str(&mut vm.rt, AUTHOR)?;
    bind(vm, namespace, "__author__", author)?;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    for (name, value) in [("SEEK_SET", 0), ("SEEK_CUR", 1), ("SEEK_END", 2)] {
        bind(vm, namespace, name, Value::int(value).expect("a small int"))?;
    }
    // GenericAlias = type(list[int]), which the protocols' class bodies read
    let list_type = builtin(vm, "list")?;
    let int_type = builtin(vm, "int")?;
    let alias = objects::container::getitem(&mut vm.rt, list_type, int_type)?;
    let alias = vm.rt.type_of(alias).value(&vm.rt);
    bind(vm, namespace, "GenericAlias", alias)?;
    members::instantiate(vm, target, &members::IO_)?;
    for (abc, class) in REGISTER {
        let class = lookup(vm, namespace, class)?.expect("imported from _io");
        register(vm, namespace, abc, class)?;
    }
    // try: from _io import _WindowsConsoleIO ... else: RawIOBase.register(_WindowsConsoleIO)
    if let Some(console) = console {
        bind(vm, namespace, "_WindowsConsoleIO", console)?;
        register(vm, namespace, "RawIOBase", console)?;
    }
    Ok(())
}

/// `abc.register(class)` for the module's ABC `abc`.
fn register(vm: &mut VmThread, namespace: objects::Gc<objects::dict::Dict>, abc: &'static str, class: Value) -> PyResult<()> {
    let abc = lookup(vm, namespace, abc)?.expect("a member");
    let register = attr(vm, abc, "register")?;
    call(vm, register, &[class]).map(drop)
}
