# tier: 7
# features: program, jit, gc, iterators
# expect: stdout
# Rows that escape their loop: under `--jit=on` each row is a trace allocation the sink
# pass cannot remove (it is appended to a list), so every iteration calls the allocation
# helper; under `--gc-stress` each of those collects while the trace holds references in
# registers and spill slots. The rows must survive with their contents intact.


def enumerate_rows(values):
    kept = []
    total = 0
    for row in enumerate(values):
        index, value = row
        total += index * value
        kept.append(row)
    return kept, total


def zip_rows(left, right):
    kept = []
    total = 0
    for row in zip(left, right):
        a, b = row
        total += a - b
        if a % 3 == 0:
            kept.append(row)
    return kept, total


def fused_rows(values):
    # The row never escapes: unpacked straight into the targets (or sunk).
    total = 0
    for index, value in enumerate(values, 5):
        total += index ^ value
    return total


def nested_rows(values):
    # Each row holds the previous one: a chain only the trace's registers reach at first.
    chain = None
    for row in enumerate(values):
        index, value = row
        chain = (row, chain)
    length = 0
    checksum = 0
    while chain is not None:
        (index, value), chain = chain
        length += 1
        checksum = (checksum * 31 + index + value) % 1000003
    return length, checksum


def main():
    values = [(i * 7919) % 1009 for i in range(3000)]
    others = [(i * 104729) % 977 for i in range(2500)]

    kept, total = enumerate_rows(values)
    print("enumerate", len(kept), total, kept[:3], kept[-1])
    assert all(row == (i, values[i]) for i, row in enumerate(kept))

    kept, total = zip_rows(values, others)
    print("zip", len(kept), total, kept[:3], kept[-1])
    assert all(type(row) is tuple and len(row) == 2 for row in kept)

    print("fused", fused_rows(values))
    print("nested", nested_rows(values))

    # Exhaustion of the shorter zip source mid-trace leaves the longer iterator one ahead,
    # exactly as in CPython.
    longer = iter(values)
    pairs = list(zip(others[:10], longer))
    print("pairs", len(pairs), next(longer))


main()
