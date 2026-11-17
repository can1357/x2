import gc
import sys

sys.path.insert(0, sys.argv[1])
import t_roots as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


for round_ in range(3):
    show(f"young borrowed {round_}", m.young_borrowed)
    show(f"young released {round_}", m.young_released)

m.prepare_old()
for _ in range(4):
    gc.collect(0)
    gc.collect()
junk = [[i] * 8 for i in range(2000)]
del junk
show("old inline", m.old_inline)
gc.collect()
show("old inline again", m.old_inline)
