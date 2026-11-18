//! Every object a hot loop drops is finalized exactly once by the time the process exits, as in
//! the interpreter: an instance of a class with `__del__` is really allocated and registered,
//! never sunk or removed, and an elided raise builds an exception whose class has `__del__`
//! (docs/contracts/jit-ir.md §5.6, jit.md §11). Finalization is not prompt (ADR 0047), so each
//! finalizer writes its case's tag byte with `os.write` and the tags are counted at exit, where
//! every registered object is finalized (docs/contracts/gc.md (d) "At exit").

use std::process::Command;

/// Twelve shapes of dropped objects, each made `N` times in a hot loop; every finalization
/// writes the shape's tag byte (`a` to `l`). The `Late` and `LateOwn` instances made before
/// their classes gain `__del__` carry an empty tag.
const SOURCE: &str = r#"
import os
import warnings
N = 3000
def fin(self, write=os.write):
    write(1, self.tag)
class Dropped:
    tag = b"a"
    def __init__(self):
        self.a = 1
    __del__ = fin
class Base:
    __del__ = fin
class Inherited(Base):
    tag = b"b"
    def __init__(self):
        self.a = 1
class Used(Dropped):
    tag = b"c"
class Kept(Base):
    tag = b"d"
    def __init__(self):
        self.a = 1
class Inlined(Dropped):
    tag = b"e"
late_tags = [b"", b""]
class LateBase:
    pass
class Late(LateBase):
    def __init__(self):
        self.a = 1
        self.tag = late_tags[0]
class LateOwn:
    def __init__(self):
        self.a = 1
        self.tag = late_tags[1]
class Plain:
    def __init__(self):
        self.a = 1
class Reclassed:
    tag = b"g"
    __del__ = fin
class ErrInstance(Exception):
    tag = b"h"
    __del__ = fin
class ErrClass(Exception):
    tag = b"i"
    __del__ = fin
def dropped(cls):
    for _ in range(N):
        cls()
def used(cls):
    s = 0
    for _ in range(N):
        s += cls().a
    return s
def kept(cls):
    keep = [cls() for _ in range(N)]
    keep.clear()
def make():
    return Inlined()
def inlined():
    for _ in range(N):
        make()
def reclassed():
    for _ in range(N):
        o = Plain()
        o.__class__ = Reclassed
def raised_instance():
    for i in range(N):
        try:
            raise ErrInstance(i)
        except ErrInstance:
            pass
def raised_class():
    for _ in range(N):
        try:
            raise ErrClass
        except ErrClass:
            pass
def finishing(write=os.write):
    try:
        yield 1
    finally:
        write(1, b"j")
def suspended():
    for _ in range(N):
        next(finishing())
async def coro():
    pass
def unawaited():
    for _ in range(N):
        coro()
def report(message, *args, write=os.write, **kwargs):
    if "never awaited" in str(message):
        write(1, b"k")
warnings.simplefilter("always")
warnings.showwarning = report
dropped(Dropped)
dropped(Inherited)
used(Used)
kept(Kept)
inlined()
dropped(Late)
used(LateOwn)
LateBase.__del__ = fin
LateOwn.__del__ = fin
late_tags[:] = [b"f", b"l"]
dropped(Late)
used(LateOwn)
reclassed()
raised_instance()
raised_class()
suspended()
unawaited()
"#;

/// The objects each case makes.
const N: usize = 3000;

/// The case tags, in program order: dropped, inherited, used, kept, inlined, `__del__` added
/// to a base, reclassed, raised instance, raised class, suspended generator, unawaited
/// coroutine, `__del__` added to the class itself.
const TAGS: &[u8] = b"abcdefghijkl";

/// Runs [`SOURCE`] with the tier flags `flags` and checks that every case finalized `N`
/// objects and nothing else was written.
fn check(flags: &[&str]) {
    let path = std::env::temp_dir().join(format!(
        "x2_jit_finalizers_{}_{}.py",
        std::process::id(),
        flags.join("").replace(['-', '='], "")
    ));
    std::fs::write(&path, SOURCE).expect("write the program");
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(flags)
        .arg(&path)
        .env("PYTHONHASHSEED", "0")
        .output()
        .expect("run x2");
    let _ = std::fs::remove_file(&path);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "x2 {flags:?} failed: {stderr}");
    let counts: Vec<(char, usize)> = TAGS
        .iter()
        .map(|&tag| {
            #[expect(
                clippy::naive_bytecount,
                reason = "no `bytecount` dependency in a test"
            )]
            let count = output.stdout.iter().filter(|&&byte| byte == tag).count();
            (char::from(tag), count)
        })
        .collect();
    let expected: Vec<(char, usize)> = TAGS.iter().map(|&tag| (char::from(tag), N)).collect();
    assert_eq!(counts, expected, "x2 {flags:?}, stderr: {stderr}");
    assert_eq!(
        output.stdout.len(),
        TAGS.len() * N,
        "x2 {flags:?}: stray output"
    );
}

#[test]
fn the_interpreter_finalizes_every_dropped_object() {
    check(&["--jit=off", "--baseline=off"]);
}

#[test]
fn traces_finalize_every_dropped_object() {
    check(&["--jit=on", "--baseline=off"]);
}

#[test]
fn traces_over_the_baseline_tier_finalize_every_dropped_object() {
    check(&["--jit=on", "--baseline=on"]);
}

#[test]
fn stressed_traces_finalize_every_dropped_object() {
    check(&["--jit-stress"]);
}
