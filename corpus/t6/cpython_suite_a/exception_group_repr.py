# tier: 6
# features: exception_groups, async, compile
# expect: stdout
# ExceptionGroup repr comes from `exceptions` (or the saved repr of a custom
# sequence); nesting errors name subclasses; 'yield from' is rejected in an
# async function (test_exception_group, test_asyncgen).
import collections


class MyEG(ExceptionGroup): pass


class B(BaseExceptionGroup, ValueError): pass


for cls in (ExceptionGroup, MyEG, B):
    try:
        cls("x", [ValueError(1), KeyboardInterrupt(2)])
    except TypeError as error:
        print(error)

excs = [ValueError(1), TypeError(2)]
eg = MyEG("test", excs)
excs.clear()
print(repr(eg), eg.args)
d = collections.deque([ValueError(1)])
eg = ExceptionGroup("t", d)
d.clear()
print(repr(eg))
eg = BaseExceptionGroup("t", (ValueError(1), KeyboardInterrupt(2)))
print(repr(eg))
eg = ExceptionGroup("msg", [ValueError()])
eg.args = ()
print(repr(eg))
eg.args = (1,)
print(repr(eg))
print(repr(eg.derive([TypeError(3)])))


class BadSeq(collections.abc.Sequence):
    def __len__(self): return 1

    def __getitem__(self, index):
        if index == 0:
            return ValueError(1)
        raise IndexError

    def __repr__(self):
        return None


try:
    ExceptionGroup("t", BadSeq())
except TypeError as error:
    print("TypeError", error)

try:
    compile("async def f():\n    await y\n    yield from x\n", "<s>", "exec")
except SyntaxError as error:
    print(error.msg, error.lineno, error.offset)
