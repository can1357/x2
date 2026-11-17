# tier: 7
# features: program, jit, calls, closures
# expect: stdout
# Call shapes the JIT recorder must pass arguments for exactly: a module function reached
# through an attribute (`CALL_METHOD` with `NO_SELF`, inlined or recorded as an opaque
# call after a rollback), a staticmethod through an instance, a function stored in an
# instance dict, a classmethod through the class and an instance, closures over free
# variables and callees with cell variables, each in a loop hot enough to be traced.

import os
import os.path as osp

def f_env(env):
    out = []
    for k, v in env.items():
        k = os.fsencode(k)
        out.append(k)
    return out

class Box:
    @staticmethod
    def twice(x):
        return 2 * x

    @classmethod
    def make(cls, x):
        return x + 1

    def __init__(self):
        self.fn = lambda x: x - 1

def module_attr(n):
    t = 0
    for i in range(n):
        t = t + len(osp.join("a", str(i)))
    return t

def static_via_instance(n):
    b = Box()
    t = 0
    for i in range(n):
        t = t + b.twice(i)
    return t

def instance_dict_function(n):
    b = Box()
    t = 0
    for i in range(n):
        t = t + b.fn(i)
    return t

def classmethod_both(n):
    b = Box()
    t = 0
    for i in range(n):
        t = t + Box.make(i) + b.make(i)
    return t

def closure(n):
    k = 7
    def add(x):
        return x + k
    t = 0
    for i in range(n):
        t = t + add(i)
    return t

def with_cells(x):
    y = x * 2
    def inner():
        return y + x
    return inner()

def cells(n):
    t = 0
    for i in range(n):
        t = t + with_cells(i)
    return t

class Meta(type):
    @classmethod
    def describe(mcls, name, bases):
        return len(name) + len(bases) + (mcls is Meta)

    def __new__(mcls, name, bases, namespace):
        total = 0
        for i in range(200):
            total += mcls.describe(name, bases)
        namespace["total"] = total
        return super().__new__(mcls, name, bases, namespace)


class Tagged(metaclass=Meta):
    pass


class Counter:
    base = 3

    @classmethod
    def bump(cls, value):
        return value + cls.base

    @staticmethod
    def twice(value):
        return value * 2


class SubCounter(Counter):
    base = 5


def classmethod_receivers(n):
    c = Counter()
    s = SubCounter()
    t = 0
    for i in range(n):
        t += c.bump(i) + s.bump(i) + Counter.bump(i) + SubCounter.bump(i) + s.twice(i)
    return t


print(len(f_env({str(i): 1 for i in range(300)})))
print(module_attr(300), static_via_instance(300), instance_dict_function(300))
print(classmethod_both(300), closure(300), cells(300))
print(Tagged.total, classmethod_receivers(300))
