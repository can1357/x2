# tier: 1
# features: functions, recursion, loops, jit
# expect: stdout
# A recursive walk whose loop body ends with the recursive call: every return lands on the
# caller's `for` at the same pc where the callee's own loop just ended.


def walk(node, out):
    out.append(node[0])
    for child in node[1]:
        walk(child, out)


def tree(depth, width):
    if depth == 0:
        return (0, [])
    return (depth, [tree(depth - 1, width) for _ in range(width)])


def walked(n, depth, width):
    t = tree(depth, width)
    total = 0
    for _ in range(n):
        out = []
        walk(t, out)
        total += len(out) * 1000 + sum(out)
    return total


print(walked(50, 4, 3))
print(walked(7, 5, 2))
print(walked(30, 3, 4))
