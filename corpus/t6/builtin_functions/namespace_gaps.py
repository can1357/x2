# tier: 6
# features: builtins, array, typing
# expect: stdout
# frame.f_generator, TypeAliasType.__iter__ and array.array.__buffer__/__release_buffer__.
import array
import inspect
import sys
import typing


def gen():
    yield sys._getframe().f_generator


g = gen()
print(next(g) is g, sys._getframe().f_generator, g.gi_frame.f_generator is g)


async def coro():
    return sys._getframe().f_generator


c = coro()
try:
    c.send(None)
except StopIteration as stop:
    print(stop.value is c)
print(type(sys._getframe()).f_generator.__doc__)

type Alias = int
print(list(Alias), next(iter(Alias)) == typing.Unpack[Alias])

a = array.array("i", [1, 2])
m = a.__buffer__(inspect.BufferFlags.FULL_RO)
print(type(m).__name__, m.tolist(), m.format, m.readonly)
try:
    a.append(3)
except BufferError as exc:
    print("BufferError", exc)
a.__release_buffer__(m)
a.append(3)
print(a)
try:
    a.__buffer__("x")
except TypeError as exc:
    print("TypeError", exc)
print(array.array.__buffer__.__text_signature__, array.array.__release_buffer__.__text_signature__)
