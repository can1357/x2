# tier: 7
# features: kernel, exceptions, finally, iteration
# expect: stdout
class Signal(Exception):
    pass


def deepest(value):
    raise Signal(value)


def middle(value):
    return deepest(value)


def outer(value):
    return middle(value)


def main():
    lookup = {0: 3, 2: 5, 4: 7, 6: 9}
    total = 0
    finalized = 0
    for i in range(33):
        try:
            total += lookup[i % 8]
        except KeyError:
            total += 1
        iterator = iter((i % 11,))
        while True:
            try:
                total += next(iterator)
            except StopIteration:
                break
        try:
            try:
                outer(i % 7)
            except Signal as error:
                total += error.args[0]
        finally:
            finalized += 1
    print(total, finalized)


main()
