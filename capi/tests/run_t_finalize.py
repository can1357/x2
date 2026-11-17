import gc
import sys

sys.path.insert(0, sys.argv[1])
import t_finalize as m


def collect():
    for _ in range(4):
        gc.collect()


print("c owned", m.c_owned())
a = m.Res(1)
del a
collect()
print("single", m.take_log())
outer = m.Res(2, m.Res(3))
del outer
collect()
print("chain", m.take_log())
r = m.Res(4, None, True)
del r
collect()
print("resurrected", m.take_log())
m.drop_resurrected()
collect()
print("after drop", m.take_log())
