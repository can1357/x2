# tier: 3
# features: py315, traceback, attributeerror
# expect: stdout
# AttributeError suggestions look one level into public attributes.
import traceback
def last(thunk):
    try:
        thunk()
    except Exception as exc:
        print(traceback.format_exception_only(exc)[-1].rstrip())
class Engine:
    def start(self):
        return "vroom"
    @property
    def rpm(self):
        return 3000
class Car:
    def __init__(self):
        self.engine = Engine()
        self.name = "car"
last(lambda: Car().start())
last(lambda: Car().rpm)
last(lambda: Car().nothing_like_this)
class Lazyish:
    def __init__(self):
        self._hidden = Engine()
last(lambda: Lazyish().start)
class Prop:
    @property
    def engine(self):
        print("property evaluated")
        return Engine()
last(lambda: Prop().start)
