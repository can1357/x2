# RUN: --jit=on --baseline=off %s
# STDOUT: ok.out

# Traces embed weak references to these classes, so a collection must reclaim all of them.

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
