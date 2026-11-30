//! `tempfile`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.11; ADR 0217).
//!
//! The module body runs here in the source's order; every function and class but one is the
//! source's, compiled at build time with the source's line numbers (`tempfile_/members.py`;
//! an `if True:` keeps the POSIX `TemporaryFile` at its upstream indentation, and the port
//! binds `TemporaryFile = NamedTemporaryFile` instead where the source would). The exception is
//! `_RandomNameSequence`, a Rust class with the source's surface: its `rng` is the one reader of
//! `_Random`, which is therefore an implementation import (`from random import Random as
//! _Random` on first read), so importing `tempfile` no longer loads `random` and what it
//! imports until a temporary name is drawn.

use objects::compare::RichOp;
use objects::{PyResult, Rt, number, string, tuple};
use vm::VmThread;
use vm::binding::protocol::{self, Global, Name};
use vm::binding::{This, Value, native};
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, equals, has_attr, import, members, reserve, resolve, str_list};

/// The `tempfile` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "tempfile",
    doc: Some(
        "Temporary files.\n\nThis module provides generic, low- and high-level interfaces for\ncreating temporary files and directories.  All of the interfaces\nprovided by this module can be used without fear of race conditions\nexcept for 'mktemp'.  'mktemp' is subject to race conditions and\nshould not be used; it is provided for backward compatibility only.\n\nThe default path names are returned as str.  If you supply bytes as\ninput, all return values will be in bytes.  Ex:\n\n    >>> tempfile.mkstemp()\n    (4, '/tmp/tmptpu9nin8')\n    >>> tempfile.mkdtemp(suffix=b'')\n    b'/tmp/tmppbi8f0hy'\n\nThis module also provides some data items to the user:\n\n  TMP_MAX  - maximum number of names that will be tried before\n             giving up.\n  tempdir  - If this is set to a string before the first use of\n             any routine from this module, it will be considered as\n             another candidate location to store temporary files.\n",
    ),
    imports: &[("_Random", "random:Random")],
    natives: &[],
    exec,
};

/// The module's names in the order the source binds them, but `_Random` (bound on first read).
const ORDER: [&str; 50] = [
    "__all__", "_functools", "_warnings", "_io", "_os", "_shutil",
    "_errno", "_stat", "_sys", "_types", "_weakref",
    "_thread", "_allocate_lock", "_text_openflags", "_bin_openflags", "TMP_MAX", "template",
    "_once_lock", "_exists", "_infer_return_type", "_sanitize_params", "_RandomNameSequence", "_candidate_tempdir_list",
    "_get_default_tempdir", "_name_sequence", "_get_candidate_names", "_mkstemp_inner", "_dont_follow_symlinks", "_resetflags",
    "_resetperms", "_rmtree_use_dir_fd", "_resetperms_fd", "_nofollow_mode", "_resetperms_at", "gettempprefix",
    "gettempprefixb", "tempdir", "_gettempdir", "gettempdir", "gettempdirb", "mkstemp",
    "mkdtemp", "mktemp", "_TemporaryFileCloser", "_TemporaryFileWrapper", "NamedTemporaryFile", "_O_TMPFILE_WORKS",
    "TemporaryFile", "SpooledTemporaryFile", "TemporaryDirectory",
];

/// `__all__`.
const ALL: [&str; 13] = [
    "NamedTemporaryFile", "TemporaryFile",
    "SpooledTemporaryFile", "TemporaryDirectory",
    "mkstemp", "mkdtemp",
    "mktemp",
    "TMP_MAX", "gettempprefix",
    "tempdir", "gettempdir",
    "gettempprefixb", "gettempdirb",
];

/// The source's `import X as _X` statements, in order (`from random import Random as _Random`
/// between `_errno` and `_stat` is the implementation import).
const IMPORTS: [(&str, &str); 11] = [
    ("_functools", "functools"),
    ("_warnings", "warnings"),
    ("_io", "io"),
    ("_os", "os"),
    ("_shutil", "shutil"),
    ("_errno", "errno"),
    ("_stat", "stat"),
    ("_sys", "sys"),
    ("_types", "types"),
    ("_weakref", "weakref"),
    ("_thread", "_thread"),
];

/// Builds `tempfile` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    for (name, module) in IMPORTS {
        let module = import(vm, module)?;
        bind(vm, namespace, name, module)?;
    }
    let os = resolve(vm, namespace, "_os")?;
    // _allocate_lock = _thread.allocate_lock
    let thread = resolve(vm, namespace, "_thread")?;
    let allocate_lock = attr(vm, thread, "allocate_lock")?;
    bind(vm, namespace, "_allocate_lock", allocate_lock)?;
    // _text_openflags = _os.O_RDWR | _os.O_CREAT | _os.O_EXCL
    // if hasattr(_os, 'O_NOFOLLOW'): _text_openflags |= _os.O_NOFOLLOW
    let mut text_flags = attr(vm, os, "O_RDWR")?;
    for flag in ["O_CREAT", "O_EXCL"] {
        let flag = attr(vm, os, flag)?;
        text_flags = number::binary_op(&mut vm.rt, number::BinOp::Or, text_flags, flag)?;
    }
    if has_attr(vm, os, "O_NOFOLLOW")? {
        let flag = attr(vm, os, "O_NOFOLLOW")?;
        text_flags = number::inplace_op(&mut vm.rt, number::BinOp::Or, text_flags, flag)?;
    }
    bind(vm, namespace, "_text_openflags", text_flags)?;
    // _bin_openflags = _text_openflags
    // if hasattr(_os, 'O_BINARY'): _bin_openflags |= _os.O_BINARY
    let mut bin_flags = text_flags;
    if has_attr(vm, os, "O_BINARY")? {
        let flag = attr(vm, os, "O_BINARY")?;
        bin_flags = number::inplace_op(&mut vm.rt, number::BinOp::Or, bin_flags, flag)?;
    }
    bind(vm, namespace, "_bin_openflags", bin_flags)?;
    bind(vm, namespace, "TMP_MAX", Value::int(20).expect("a small int"))?;
    let template = string::from_str(&mut vm.rt, "tmp")?;
    bind(vm, namespace, "template", template)?;
    // _once_lock = _allocate_lock()
    let once_lock = objects::call::call(&mut vm.rt, allocate_lock, &[], Value::NONE)?;
    bind(vm, namespace, "_once_lock", once_lock)?;
    let class = RandomNameSequence::PY.create(vm, target)?;
    bind(vm, namespace, "_RandomNameSequence", class)?;
    bind(vm, namespace, "_name_sequence", Value::NONE)?;
    // _rmtree_use_dir_fd = ({_os.chmod, _os.unlink, _os.lstat} <= _os.supports_dir_fd
    //                       and _os.chmod in _os.supports_fd)
    let use_dir_fd = rmtree_use_dir_fd(vm, os)?;
    bind(vm, namespace, "_rmtree_use_dir_fd", use_dir_fd)?;
    // try: _nofollow_mode = _os.O_RDONLY | _os.O_NONBLOCK | _os.O_NOFOLLOW
    // except AttributeError: _nofollow_mode = None
    let nofollow = match nofollow_mode(vm, os) {
        Ok(mode) => mode,
        Err(_) if vm.rt.catch(objects::Exc::AttributeError) => Value::NONE,
        Err(raised) => return Err(raised),
    };
    bind(vm, namespace, "_nofollow_mode", nofollow)?;
    bind(vm, namespace, "tempdir", Value::NONE)?;
    // if _os.name != 'posix' or _sys.platform == 'cygwin': TemporaryFile = NamedTemporaryFile
    // else: _O_TMPFILE_WORKS = hasattr(_os, 'O_TMPFILE'); def TemporaryFile(...): ...
    let os_name = attr(vm, os, "name")?;
    let posix = equals(vm, os_name, "posix")?;
    let mut unlink_open = number::truthy(&mut vm.rt, posix)?;
    if unlink_open {
        let sys = resolve(vm, namespace, "_sys")?;
        let platform = attr(vm, sys, "platform")?;
        let cygwin = equals(vm, platform, "cygwin")?;
        unlink_open = !number::truthy(&mut vm.rt, cygwin)?;
    }
    if unlink_open {
        let works = has_attr(vm, os, "O_TMPFILE")?;
        bind(vm, namespace, "_O_TMPFILE_WORKS", Value::from_bool(works))?;
    } else {
        super::port::take(vm, namespace, "_O_TMPFILE_WORKS")?;
    }
    // Every other function and class, at its upstream line.
    members::instantiate(vm, target, &members::TEMPFILE_)?;
    if !unlink_open {
        let named = resolve(vm, namespace, "NamedTemporaryFile")?;
        bind(vm, namespace, "TemporaryFile", named)?;
    }
    Ok(())
}

/// `{_os.chmod, _os.unlink, _os.lstat} <= _os.supports_dir_fd and _os.chmod in
/// _os.supports_fd`, with `and`'s value.
fn rmtree_use_dir_fd(vm: &mut VmThread, os: Value) -> PyResult<Value> {
    let functions = objects::set::new(&mut vm.rt)?;
    for name in ["chmod", "unlink", "lstat"] {
        let function = attr(vm, os, name)?;
        objects::set::add_any(&mut vm.rt, functions, function)?;
    }
    let dir_fd = attr(vm, os, "supports_dir_fd")?;
    let subset = objects::compare::rich_compare(&mut vm.rt, functions, dir_fd, RichOp::Le)?;
    if !number::truthy(&mut vm.rt, subset)? {
        return Ok(subset);
    }
    let chmod = attr(vm, os, "chmod")?;
    let supports_fd = attr(vm, os, "supports_fd")?;
    Ok(Value::from_bool(objects::container::contains(&mut vm.rt, supports_fd, chmod)?))
}

/// `_os.O_RDONLY | _os.O_NONBLOCK | _os.O_NOFOLLOW`.
fn nofollow_mode(vm: &mut VmThread, os: Value) -> PyResult<Value> {
    let mut mode = attr(vm, os, "O_RDONLY")?;
    for flag in ["O_NONBLOCK", "O_NOFOLLOW"] {
        let flag = attr(vm, os, flag)?;
        mode = number::binary_op(&mut vm.rt, number::BinOp::Or, mode, flag)?;
    }
    Ok(mode)
}

static OS: Global = Global::new("tempfile", "_os");
static RANDOM: Global = Global::new("tempfile", "_Random");
static GETPID: Name = Name::new("getpid");
static RNG: Name = Name::new("rng");
static RNG_STATE: Name = Name::new("_rng");
static RNG_PID: Name = Name::new("_rng_pid");
static CHOICES: Name = Name::new("choices");
static CHARACTERS: Name = Name::new("characters");
static JOIN: Name = Name::new("join");
static K: Name = Name::new("k");

/// `tempfile._RandomNameSequence`.
pub(crate) struct RandomNameSequence;

#[native(py, open, module = "tempfile", name = "_RandomNameSequence", firstlineno = 134,
         fields = ["_rng", "_rng_pid"],
         doc = "An instance of _RandomNameSequence generates an endless\nsequence of unpredictable strings which can safely be incorporated\ninto file names.  Each string is eight characters long.  Multiple\nthreads can safely use the same instance at the same time.\n\n_RandomNameSequence is an iterator.")]
impl RandomNameSequence {
    // The alphabet of the names.
    #[native(attr)]
    fn characters(rt: &mut Rt) -> PyResult<Value> {
        string::from_str(rt, "abcdefghijklmnopqrstuvwxyz0123456789_")
    }

    // A `_Random()` per process, made again after a fork.
    #[getter]
    fn rng(this: This, rt: &mut Rt) -> PyResult<Value> {
        // cur_pid = _os.getpid()
        let os = OS.get_for(rt, this.value())?;
        let pid = protocol::call_method(rt, os, &GETPID, &[], Value::NONE)?;
        // if cur_pid != getattr(self, '_rng_pid', None):
        let key = RNG_PID.get(rt)?;
        let last = objects::attribute::getattr_opt(rt, this.value(), key)?.unwrap_or(Value::NONE);
        let changed = objects::compare::rich_compare(rt, pid, last, RichOp::Ne)?;
        if number::truthy(rt, changed)? {
            // self._rng = _Random(); self._rng_pid = cur_pid
            let random = RANDOM.get_for(rt, this.value())?;
            let generator = objects::call::call(rt, random, &[], Value::NONE)?;
            protocol::setattr(rt, this.value(), &RNG_STATE, generator)?;
            protocol::setattr(rt, this.value(), &RNG_PID, pid)?;
        }
        // return self._rng
        protocol::getattr(rt, this.value(), &RNG_STATE)
    }

    // The sequence is its own iterator.
    fn __iter__(this: This) -> Value {
        this.value()
    }

    // ''.join(self.rng.choices(self.characters, k=8))
    fn __next__(this: This, rt: &mut Rt) -> PyResult<Value> {
        let rng = protocol::getattr(rt, this.value(), &RNG)?;
        let characters = protocol::getattr(rt, this.value(), &CHARACTERS)?;
        let k = K.get(rt)?;
        let kwnames = tuple::from_slice(rt, &[k])?;
        let eight = Value::int(8).expect("a small int");
        let chosen = protocol::call_method(rt, rng, &CHOICES, &[characters, eight], kwnames)?;
        let empty = string::from_str(rt, "")?;
        protocol::call_method(rt, empty, &JOIN, &[chosen], Value::NONE)
    }
}
