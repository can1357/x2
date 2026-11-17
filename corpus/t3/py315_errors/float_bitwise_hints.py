# tier: 3
# features: py315, traceback, attributeerror
# expect: stdout
# Bitwise operator hints for float, and ordinary suggestions still apply.
import traceback
def last(thunk):
    try:
        thunk()
    except Exception as exc:
        print(traceback.format_exception_only(exc)[-1].rstrip())
for name in ("__or__", "__and__", "__xor__", "__lshift__", "__rshift__"):
    last(lambda name=name: getattr(1.5, name))
last(lambda: (1.5).__invert__)
last(lambda: [].apend(1))
last(lambda: "x".uper())
last(lambda: {}.itms())
last(lambda: None.push)
last(lambda: (1).push)
class Thing:
    def __init__(self):
        self.position = 1
last(lambda: Thing().positon)
last(lambda: Thing().push)
