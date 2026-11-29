# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --jit-hotloop=4 --gc-verify %s

from ctors import Alternate, Packet, make, total

assert total(Packet, 128) == 8128
Packet.__init__.__code__ = Alternate.__init__.__code__
assert total(Packet, 128) == 9408

def init(self, x):
    self.x = x + 100
Packet.__init__ = init
assert total(Packet, 128) == 20928

def after_new(self, x):
    self.x = x + 20

def replace_init(cls, x):
    cls.__init__ = after_new
    return object.__new__(cls)

Packet.__new__ = staticmethod(replace_init)
assert make(Packet, 5).x == 25
Packet.__new__ = staticmethod(lambda cls, x: {'x': x + 1})
assert make(Packet, 5) == {'x': 6}

class Meta(type):
    def __call__(cls, x):
        return {'x': x + 70}

class Custom(Packet, metaclass=Meta):
    pass

assert make(Custom, 1) == {'x': 71}
# STDOUT: constructor interop ok
print("constructor interop ok")
