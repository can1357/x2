# tier: 3
# features: py315, traceback, unicode
# expect: stdout
# Non-ASCII suggestions are shown together with their ascii() spelling.
import traceback
def last(thunk):
    try:
        thunk()
    except Exception as exc:
        print(ascii(traceback.format_exception(exc)[-1].rstrip()))
class Obj:
    def __init__(self):
        self.café = 1
        self.naïve = 2
last(lambda: Obj().cafe)
last(lambda: Obj().naive)
def f():
    été = 3
    return ete
last(f)
def g():
    value = 1
    return valuee
last(g)
