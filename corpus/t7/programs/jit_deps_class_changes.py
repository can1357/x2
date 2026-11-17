# tier: 7
# features: program, jit, classes, invalidation
# expect: stdout
# Traces that rely on a class staying as it was (method tables, class constants, the class
# of a constructor call) while the class changes in the middle of a hot loop: from the loop
# body itself, from a callee, from a property getter run by an attribute load, through a base
# class, and by giving instances a shadowing attribute. Every result must be the one the
# interpreter computes iteration by iteration.

class Base:
    scale = 1
    def get(self):
        return 1

class Child(Base):
    pass

def two(self):
    return 2

def three(self):
    return 3

def body_mutation(n):
    c = Child()
    total = 0
    for i in range(n):
        total += c.get() * Child.scale
        if i == n // 2:
            Child.get = two
            Child.scale = 10
    del Child.get
    Child.scale = 1
    return total

def mutate_base():
    Base.get = three

def callee_mutation(n):
    c = Child()
    total = 0
    for i in range(n):
        total += c.get()
        if i == n // 3:
            mutate_base()
    Base.get = lambda self: 1
    return total

class Sneaky:
    def __init__(self):
        self.calls = 0
    @property
    def tick(self):
        self.calls += 1
        if self.calls == 700:
            Sneaky.value = lambda self: 5
        return 0
    def value(self):
        return 4

def property_mutation(n):
    s = Sneaky()
    total = 0
    for i in range(n):
        total += s.tick + s.value()
    return total

class Point:
    def __init__(self, x):
        self.x = x

def constructor_mutation(n):
    total = 0
    for i in range(n):
        total += Point(i).x
        if i == 900:
            def init(self, x):
                self.x = -x
            Point.__init__ = init
    return total

def shadowing(n):
    c = Child()
    total = 0
    for i in range(n):
        total += c.get()
        if i == 400:
            c.get = lambda: 7
    return total

for f in (body_mutation, callee_mutation, property_mutation, constructor_mutation, shadowing):
    print(f.__name__, f(2000), f(3000))
