# Lookups of signed 64-bit keys in sorted nodes, as B-tree and sorted-array maps do: bisect_left,
# an == check and a checksum of the found values in an unbounded accumulator.
from bisect import bisect_left

M64 = (1 << 64) - 1
NODE = 31
N = 40000

def signed(x):
    return x - (1 << 64) if x >> 63 else x

def main():
    x = 1
    pool = []
    for _ in range(NODE * 64):
        x = (x * 6364136223846793005 + 1442695040888963407) & M64
        pool.append(signed(x))
    nodes = []
    for i in range(0, len(pool), NODE):
        keys = sorted(pool[i:i + NODE])
        nodes.append((keys, [k ^ 0x5DEECE66D for k in keys]))
    queries = [k + (j & 1) for j, k in enumerate(pool)]
    acc = 0
    found = 0
    for r in range(N // len(nodes)):
        for keys, vals in nodes:
            for q in queries[r % 7::97]:
                i = bisect_left(keys, q)
                if i < NODE and keys[i] == q:
                    acc += vals[i] + 1
                    found += 1
    print(found, acc & M64)

main()
