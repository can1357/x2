# tier: 6
# features: sys, setprofile
# expect: stdout
import sys
log = []
def profiler(frame, event, arg):
    name = frame.f_code.co_name if event in ("call", "return") else getattr(arg, "__name__", "?")
    if name in ("inner", "outer", "len"):
        log.append((event, name))

def inner():
    return len([1, 2])

def outer():
    return inner() + 1

sys.setprofile(profiler)
outer()
sys.setprofile(None)
for entry in log:
    print(*entry)
print(sys.getprofile())
