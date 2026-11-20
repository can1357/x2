//! `mmap` and `_posixshmem` (CPython 3.15.2): file-backed and anonymous maps, buffer
//! exports pinning the mapping, slicing and item assignment, the platform's `resize` (absent on macOS), `flush` flags and `set_name`, and
//! CPython's error messages (the program's assertions pass under CPython).
//!
//! Budget by design: one normally bootstrapped Match interpreter for the stdlib program and
//! one native-only program (`import mmap` only) under GC stress.

#[path = "../../vm/tests/support/mod.rs"]
mod support;

use objects::dict::{self, Dict};
use objects::{Gc, intern};
use vm::{VmThread, call, function};

type Init = fn(&mut VmThread) -> objects::PyResult<abi::Value>;

const NATIVE: &[(&str, Init)] = &[
    ("mmap", builtins::stdlib::mmap::init),
    ("_posixshmem", builtins::stdlib::posixshmem::init),
];

fn interpreter() -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install_with_options(vm, &builtins::InstallOptions::default())
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    for (name, init) in NATIVE {
        vm::import::register_native(vm, name, *init);
    }
    interp
}

/// Runs `source` as `__main__`, compiled with `filename`; `stress` collects at every
/// allocation while it runs.
fn run(vm: &mut VmThread, source: &str, filename: &str, stress: gc::Stress) {
    let unit = vm::source::compile(
        vm,
        source.as_bytes(),
        filename,
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let namespace = dict::new(&mut vm.rt).expect("namespace");
    let globals = Gc::<Dict>::exact(namespace).expect("dict");
    let name = vm.rt.name(objects::Name::DunderName);
    let main = intern::intern_static(&mut vm.rt, "__main__").expect("main name");
    dict::setitem(&mut vm.rt, globals, name, main).expect("module name");
    let function = function::new(vm, code, namespace, vm.builtins()).expect("function");
    let previous = vm.rt.heap().stress();
    vm.rt.heap_mut().set_stress(stress);
    let result = call::run_with_locals(vm, function, namespace);
    vm.rt.heap_mut().set_stress(previous);
    result.unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

const PROGRAM: &str = r#"import mmap, os, sys, tempfile
import _posixshmem


def error(function, *args, **kwargs):
    try:
        function(*args, **kwargs)
    except Exception as exc:
        return type(exc).__name__, str(exc)
    raise AssertionError('no error')


fd, path = tempfile.mkstemp()
try:
    os.write(fd, b'hello\nworld\nlast')
    m = mmap.mmap(fd, 0)
    assert len(m) == 16 and m.size() == 16 and not m.closed
    assert repr(m) == '<mmap.mmap closed=False, access=ACCESS_DEFAULT, length=16, pos=0, offset=0>'
    assert m[0] == 104 and m[-1] == 116 and m[:5] == b'hello' and m[::-4] == b't\nol'
    assert m.readline() == b'hello\n' and m.tell() == 6
    assert m.read(3) == b'wor' and m.read_byte() == 108
    assert m.find(b'l') == 12 and m.rfind(b'l') == 12
    assert m.find(b'o', 0) == 4 and m.rfind(b'o', 0, 9) == 7 and m.find(b'zz', 0) == -1
    assert m.find(b'', 0) == 0 and m.rfind(b'', 0) == 16
    assert m.seek(0) == 0 and m.seek(-2, 2) == 14 and m.seek(1, 1) == 15
    m[0] = 72
    m[1:3] = b'EL'
    m[4:10:5] = b'Ow'
    m.move(12, 0, 2)
    assert m[:] == b'HELlO\nworwd\nHEst'
    m.seek(15)
    m.write_byte(84)
    assert m.write(b'') == 0
    m.flush()
    with open(path, 'rb') as file:
        assert file.read() == b'HELlO\nworwd\nHEsT'
    view = memoryview(m)
    assert not view.readonly and view.nbytes == 16 and view.format == 'B'
    assert error(m.close) == ('BufferError', 'cannot close exported pointers exist')
    if sys.platform != 'darwin':
        assert error(m.resize, 4) == ('BufferError', "mmap can't resize with extant buffers exported.")
    view[0] = 74
    view.release()
    assert m[0] == 74
    with m as same:
        assert same is m
    assert m.closed and repr(m) == '<mmap.mmap closed=True>'
    for operation in (m.read, m.tell, m.size, lambda: m[0], lambda: len(m), m.flush):
        assert error(operation) == ('ValueError', 'mmap closed or invalid')
    assert m.close() is None
    readonly = mmap.mmap(fd, 5, access=mmap.ACCESS_READ)
    with memoryview(readonly) as exported:
        assert exported.readonly
    assert error(readonly.write, b'x') == ('TypeError', "mmap can't modify a readonly memory map.")
    assert error(readonly.__setitem__, 0, 1) == ('TypeError', "mmap can't modify a readonly memory map.")
    if sys.platform != 'darwin':
        assert error(readonly.resize, 2) == ('TypeError', "mmap can't resize a readonly or copy-on-write memory map.")
    readonly.close()
    untracked = mmap.mmap(fd, 0, trackfd=False)
    assert error(untracked.size) == ('ValueError', "can't get size with trackfd=False")
    if sys.platform != 'darwin':
        assert error(untracked.resize, 3) == ('ValueError', "mmap can't resize with trackfd=False.")
    untracked.close()
    tracked = mmap.mmap(fd, 0)
    if sys.platform == 'darwin':
        assert not hasattr(tracked, 'resize') and 'resize' not in dir(mmap.mmap)
    else:
        tracked.resize(32)
        assert len(tracked) == 32 and os.fstat(fd).st_size == 32
    tracked.close()
    assert error(mmap.mmap, fd, 100) == ('ValueError', 'mmap length is greater than file size')
    assert error(mmap.mmap, fd, 0, offset=4096 * 64) == ('ValueError', 'mmap offset is greater than file size')
finally:
    os.close(fd)
    os.unlink(path)

anonymous = mmap.mmap(-1, 16)
assert anonymous.write(b'abc') == 3 and anonymous[:4] == b'abc\x00'
assert list(anonymous)[:3] == [b'a', b'b', b'c'] and b'a' in anonymous and 97 not in anonymous
assert anonymous.seekable() and anonymous.madvise(mmap.MADV_NORMAL) is None
assert anonymous.size() == 16
assert error(mmap.mmap(-1, 4, trackfd=False).size) == ('ValueError', "can't get size with trackfd=False")
assert error(anonymous.seek, 17) == ('ValueError', 'seek out of range')
assert error(anonymous.seek, 0, 3) == ('ValueError', 'unknown seek type')
assert error(anonymous.__getitem__, 16) == ('IndexError', 'mmap index out of range')
assert error(anonymous.__getitem__, 'x') == ('TypeError', 'mmap indices must be integers')
assert error(anonymous.__setitem__, 0, 256) == ('ValueError', 'mmap item value must be in range(0, 256)')
assert error(anonymous.__setitem__, 0, b'x') == ('TypeError', 'mmap item value must be an int')
assert error(anonymous.__setitem__, 100, b'x') == ('TypeError', 'mmap item value must be an int')
assert error(anonymous.__setitem__, 100, 300) == ('ValueError', 'mmap item value must be in range(0, 256)')
assert error(anonymous.__setitem__, slice(0, 2), b'x') == ('IndexError', 'mmap slice assignment is wrong size')
assert error(anonymous.__delitem__, 0) == ('TypeError', "mmap doesn't support item deletion")
assert error(anonymous.write, b'x' * 20) == ('ValueError', 'data out of range')
assert error(anonymous.read, 'x') == ('TypeError', "argument should be integer or None, not 'str'")
assert error(anonymous.write_byte, 256) == ('OverflowError', 'unsigned byte integer is greater than maximum')
assert error(anonymous.move, 0, 14, 3) == ('ValueError', 'source, destination, or count out of range')
assert error(anonymous.flush, 1, 16) == ('ValueError', 'flush values out of range')
assert (mmap.MS_ASYNC, mmap.MS_INVALIDATE, mmap.MS_SYNC) == ((1, 2, 16) if sys.platform == 'darwin' else (1, 2, 4))
assert anonymous.flush(0, 16, flags=mmap.MS_ASYNC) is None and anonymous.flush(flags=mmap.MS_SYNC) is None
assert error(anonymous.flush, 0, 16, 4) == ('TypeError', 'flush() takes at most 2 positional arguments (3 given)')
assert error(anonymous.flush, 0, 16, 4, 5) == ('TypeError', 'flush() takes at most 3 arguments (4 given)')
assert error(anonymous.flush, offset=0) == ('TypeError', "flush() got an unexpected keyword argument 'offset'")
assert error(anonymous.flush, 0, None) == ('TypeError', "'NoneType' object cannot be interpreted as an integer")
assert error(anonymous.flush, flags='a') == ('TypeError', "'str' object cannot be interpreted as an integer")
assert error(anonymous.flush, flags=2**70) == ('OverflowError', 'Python int too large to convert to C int')
assert error(anonymous.flush, flags=-1) == ('OSError', '[Errno 22] Invalid argument')
assert error(anonymous.flush, 1) == ('OSError', '[Errno 22] Invalid argument')
assert anonymous.flush(0, -1, flags=0) is None and anonymous.flush(4096 * 0, 16) is None
assert error(anonymous.set_name, b'x') == ('TypeError', 'set_name() argument must be str, not bytes')
assert error(anonymous.set_name, None) == ('TypeError', 'set_name() argument must be str, not None')
assert error(anonymous.set_name) == ('TypeError', 'mmap.set_name() takes exactly one argument (0 given)')
assert error(anonymous.set_name, 'a\0b') == ('ValueError', 'embedded null character')
assert error(anonymous.set_name, '\ud800')[0] == 'UnicodeEncodeError'
if sys.platform == 'darwin':
    assert error(anonymous.set_name, 'x') == ('NotImplementedError', 'Annotation of mmap is not supported on this platform')
assert error(anonymous.madvise, mmap.MADV_NORMAL, 16) == ('ValueError', 'madvise start out of bounds')
assert error(anonymous.find, 'x') == ('TypeError', "a bytes-like object is required, not 'str'")
view = memoryview(anonymous)
del anonymous
assert view[:3].tobytes() == b'abc'
view.release()
assert error(mmap.mmap, -1, -1) == ('OverflowError', 'memory mapped length must be positive')
assert error(mmap.mmap, -1, 10, access=5) == ('ValueError', 'mmap invalid access parameter.')
assert error(mmap.mmap, -1, 10, access=mmap.ACCESS_READ, flags=mmap.MAP_PRIVATE) == ('ValueError', "mmap can't specify both access and flags, prot.")
assert error(mmap.mmap, -1, 10, foo=1) == ('TypeError', "this function got an unexpected keyword argument 'foo'")
assert error(mmap.mmap, -1) == ('TypeError', "function missing required argument 'length' (pos 2)")
assert repr(mmap.mmap(-1, 4, prot=mmap.PROT_READ)) == '<mmap.mmap closed=False, access=ACCESS_READ, length=4, pos=0, offset=0>'
assert mmap.ACCESS_COPY == 3 and mmap.PAGESIZE == mmap.ALLOCATIONGRANULARITY and mmap.error is OSError

name = '/x2-shm-%d' % os.getpid()
shared = _posixshmem.shm_open(name, os.O_CREAT | os.O_EXCL | os.O_RDWR, 0o600)
try:
    os.ftruncate(shared, mmap.PAGESIZE)
    region = mmap.mmap(shared, mmap.PAGESIZE)
    region[:5] = b'share'
    region.close()
    again = _posixshmem.shm_open(name, os.O_RDWR)
    assert mmap.mmap(again, 5)[:] == b'share'
    os.close(again)
    assert error(_posixshmem.shm_open, name, os.O_CREAT | os.O_EXCL | os.O_RDWR) == ('FileExistsError', "[Errno 17] File exists: '%s'" % name)
finally:
    os.close(shared)
    _posixshmem.shm_unlink(name)
assert error(_posixshmem.shm_unlink, name) == ('FileNotFoundError', "[Errno 2] No such file or directory: '%s'" % name)
assert error(_posixshmem.shm_unlink, b'x') == ('TypeError', 'shm_unlink() argument must be str, not bytes')
"#;

/// Native only: exports outliving the object, slices and iteration while every allocation
/// collects.
const STRESS: &str = r"import mmap
m = mmap.mmap(-1, 64)
m[:5] = b'hello'
view = memoryview(m)
items = list(m)[:5]
assert items == [b'h', b'e', b'l', b'l', b'o']
del m
assert view[1:4].tobytes() == b'ell' and bytes(view[::16]) == b'h\x00\x00\x00'
view.release()
";

#[test]
fn file_and_anonymous_maps_and_shared_memory_match_cpython() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(vm, PROGRAM, "/mmap-tests.py", gc::Stress::Off);
}

#[test]
fn exports_outlive_the_map_under_collection_stress() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(vm, "import mmap\n", "/mmap-import.py", gc::Stress::Off);
    run(vm, STRESS, "/mmap-stress.py", gc::Stress::On);
}
