# A dict keyed by signed 64-bit ints (hashes, ids, timestamps in ns): insert, hit and miss
# lookups, update, delete half, then iterate.
M64 = (1 << 64) - 1
N = 120000

def main():
    x = 7
    keys = []
    for _ in range(N):
        x = (x * 6364136223846793005 + 1442695040888963407) & M64
        keys.append(x - (1 << 64) if x >> 63 else x)
    d = {}
    for k in keys:
        d[k] = k >> 3
    acc = 0
    for k in keys:
        acc += d[k]
    miss = 0
    for k in keys:
        if k + 1 not in d:
            miss += 1
    for k in keys:
        d[k] += 1
    for k in keys[::2]:
        del d[k]
    for k, v in d.items():
        acc ^= k + v
    print(len(d), miss, acc & M64)

main()
