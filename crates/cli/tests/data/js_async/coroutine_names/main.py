# RUN: %s
# RUN: --gc-stress %s
# STDOUT: coroutine worker worker
# STDOUT: renamed worker
# STDOUT: renamed Q.renamed <coroutine object Q.renamed
# STDOUT: __name__ must be set to a string object
# STDOUT: 7
# STDOUT: pygen pygen later Later.later
# STDOUT: pygen Own.name 1
import asyncio
import gc
import sys
import names


def pygen():
    yield 1


async def main():
    frame = None

    def capture():
        nonlocal frame
        frame = sys._getframe(1)

    pending = names.start(capture)
    co = frame.f_generator
    print(type(co).__name__, co.__name__, co.__qualname__)
    # A JavaScript body keeps no names of its own until Python assigns one.
    co.__name__ = "renamed"
    gc.collect()
    print(co.__name__, co.__qualname__)
    co.__qualname__ = "Q.renamed"
    gc.collect()
    print(co.__name__, co.__qualname__, repr(co).split(" at ")[0])
    try:
        co.__name__ = 3
    except TypeError as e:
        print(e)
    names.finish()
    print(await pending)
    # A Python body keeps the names its function had when it was created.
    g = pygen()
    pygen.__name__ = "later"
    pygen.__qualname__ = "Later.later"
    gc.collect()
    print(g.__name__, g.__qualname__, pygen().__name__, pygen().__qualname__)
    g.__qualname__ = "Own.name"
    print(g.__name__, g.__qualname__, next(g))


asyncio.run(main())
