//! Python classes stay collectable under `--jit=on`: traces that embed a class as a constant
//! hold it weakly, so dropped classes die at the next `gc.collect()` (docs/contracts/jit.md
//! §10, `JitEngine::sweep_weak`).

mod support;

use std::process::Command;

/// Makes 1200 classes of six kinds in a hot loop, instantiates each in a hot inner loop (the
/// traces embed the classes), drops them and checks that every one died.
const SOURCE: &str = r#"
import gc
import weakref
class Base:
    pass
class Meta(type):
    pass
def make(kind, index):
    if kind == 0:
        return type(f"Plain{index}", (Base,), {})
    if kind == 1:
        class WithInstance(Base):
            def __init__(self):
                self.value = index
        return WithInstance
    if kind == 2:
        return Meta(f"Made{index}", (Base,), {"x": index})
    if kind == 3:
        class Slotted(Base):
            __slots__ = ("a", "b")
        return Slotted
    if kind == 4:
        class WithProperty(Base):
            @property
            def value(self):
                return index
        return WithProperty
    class WithClosure(Base):
        def get(self):
            return index + len(__class__.__name__)
    return WithClosure
refs = weakref.WeakSet()
def use(cls):
    made = 0
    for _ in range(40):
        cls()
        made += 1
    return made
def build():
    total = 0
    for index in range(1200):
        cls = make(index % 6, index)
        total += use(cls)
        refs.add(cls)
    return total
assert build() == 48000
# The interpreter's call-site caches remember the last class called: point them at `Base`.
assert use(Base) == 40
gc.collect()
assert len(refs) == 0, ('dropped classes stay alive', len(refs))
assert Base.__subclasses__() == [], Base.__subclasses__()
print("ok")
"#;

#[test]
fn dropped_classes_die_under_the_jit() {
    let path = std::env::temp_dir().join(format!("x2_jit_classes_{}.py", std::process::id()));
    std::fs::write(&path, SOURCE).expect("write the program");
    let output = Command::new(support::x2())
        .args(["--jit=on", "--baseline=off"])
        .arg(&path)
        .env("PYTHONHASHSEED", "0")
        .output()
        .expect("run x2");
    let _ = std::fs::remove_file(&path);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "x2 failed: {stderr}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "ok\n",
        "stderr: {stderr}"
    );
}
