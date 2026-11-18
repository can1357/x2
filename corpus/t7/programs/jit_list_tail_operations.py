# tier: 7
# features: program, jit, gc, lists
# expect: stdout


def append_each(receivers):
    for i, receiver in enumerate(receivers):
        receiver.append((i,))


def grow_during_iteration(source, target, extra):
    total = 0
    for (n,) in source:
        if n < extra:
            target.append((n + extra,))
        total += n
    return total


def drain(source, alias, count):
    total = 0
    empty = 0
    for _ in range(count):
        try:
            (n,) = source.pop()
        except IndexError:
            empty += 1
        else:
            total += n + len(alias)
    return total, empty


class OffsetList(list):
    def append(self, item):
        super().append((item[0] + 100,))

    def pop(self):
        (n,) = super().pop()
        return (n + 200,)


def main():
    full = [[(i,)] for i in range(8)]
    shared = [(0,)] * 16
    shared.pop()
    append_each(full + [shared] * 128)
    print(full[3], len(shared), shared[15], shared[-1])

    items = [(n,) for n in range(32)]
    print(grow_during_iteration(items, items, 32), len(items))
    print(drain(items, items, 66), items)

    items = OffsetList((n,) for n in range(32))
    print(grow_during_iteration(items, items, 32), len(items), items[-1])
    print(drain(items, items, 66), items)


main()
