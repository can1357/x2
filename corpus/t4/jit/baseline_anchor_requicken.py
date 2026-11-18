# tier: 4
# features: classes, jit
# expect: stdout
# A loop whose attribute site is quickened, then compiled with a call's return point
# anchored right before it; a subclass attribute that newly shadows the base's must be
# seen by the compiled code's generic steps (the anchor's current opcode, not the one at
# compilation).


class Base:
    a = 2

    def m(self, i):
        return i + self.a


class Sub(Base):
    pass


def run(objs, n, mutate):
    t = 0
    for i in range(n):
        o = objs[i % len(objs)]
        t += o.m(i) + o.a
        if mutate and i == 1:
            Sub.a = 0.5
    return t


plain = [Base(), Base()]
for _ in range(300):
    run(plain, 8, False)
mixed = [Base(), Sub(), Base()]
print(run(mixed, 1, False))
print(run(mixed, 400, True))
print(run(mixed, 400, False))
