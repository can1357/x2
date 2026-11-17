# tier: 6
# features: py315, contextlib
# expect: stdout
# ExitStack looks up __enter__/__exit__ with descriptor semantics (3.15).
from contextlib import ExitStack, AsyncExitStack
class Static:
    @staticmethod
    def __enter__():
        print("static enter")
        return "S"
    @staticmethod
    def __exit__(*exc):
        print("static exit", exc[0])
class Classy:
    @classmethod
    def __enter__(cls):
        return cls.__name__
    @classmethod
    def __exit__(cls, *exc):
        print("class exit", cls.__name__)
class InstanceOnly:
    def __init__(self):
        self.__enter__ = lambda: "never"
        self.__exit__ = lambda *a: None
with ExitStack() as stack:
    print(stack.enter_context(Static()), stack.enter_context(Classy()))
with ExitStack() as stack:
    try:
        stack.enter_context(InstanceOnly())
    except TypeError as exc:
        print("TypeError", exc)
class OnlyEnter:
    def __enter__(self):
        return self
try:
    ExitStack().enter_context(OnlyEnter())
except TypeError as exc:
    print("TypeError", exc)
with ExitStack() as stack:
    stack.push(Static())
    stack.callback(print, "callback ran")
def run(coro):
    try:
        coro.send(None)
    except StopIteration as stop:
        return stop.value
async def main():
    async with AsyncExitStack() as stack:
        try:
            await stack.enter_async_context(Static())
        except TypeError as exc:
            print("TypeError", exc)
run(main())
