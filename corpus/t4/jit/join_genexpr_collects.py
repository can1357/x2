# tier: 4
# features: generators, str, join, jit, gc
# expect: stdout
# `sep.join(<generator expression>)` whose items are fresh strings built by Python calls:
# the join's result is allocated after the generator finished, so a collection there must
# still see the collected items (and the nested joins' own results).


def piece(i):
    return "<" + str(i) * 3 + ">" + "x" * (i % 7)


def row(n):
    return "{" + ",".join(piece(i) + ":" + str(i * i) for i in range(n)) + "}"


def table(m):
    return "[" + ";".join(row(j % 9 + 1) for j in range(m)) + "]"


total = 0
last = ""
for k in range(400):
    last = table(k % 13 + 2)
    total += len(last) + ord(last[len(last) // 2])
    junk = [str(j) + "y" * 40 for j in range(k % 30)]
print(total)
print(last[:80])
print(last[-60:])
