import sys

sys.path.insert(0, sys.argv[1])
import t_seqitem as m


class Seq:
    def __len__(self):
        return 2

    def __getitem__(self, i):
        return ("item", i)


def show(label, func):
    try:
        print(label, "->", func())
    except Exception as e:
        print(label, "!!", type(e).__name__, e)


for seq in (("a", "b"), ["a", "b"], "ab", Seq()):
    name = type(seq).__name__
    for i in (0, 1, -1, -2, -3, 2):
        show(f"{name}[{i}]", lambda: m.get(seq, i))
show("list set -3", lambda: m.set(["a", "b"], -3, "z"))
show("list set -1", lambda: m.set(["a", "b"], -1, "z"))
show("list del -3", lambda: m.delete(["a", "b"], -3))
show("list del -2", lambda: m.delete(["a", "b"], -2))
