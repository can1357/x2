import sys

sys.path.insert(0, sys.argv[1])
import w8_build as m


def func(*args, **kwargs):
    return ("func", args, kwargs)


class Target:
    attr = 5

    def method(self, *args):
        return ("method", args)


for item in m.build_matrix():
    print(ascii(item))
print("steal_on_error", m.steal_on_error())
for item in m.calls(func, Target()):
    print(ascii(item))
