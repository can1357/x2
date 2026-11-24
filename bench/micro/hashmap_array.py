# An open-addressing hash map over array('q'), keys and values interleaved, Fibonacci hashing
# with a 64-bit multiply and linear probing: the shape of hand-written Python hash tables.
from array import array

M64 = (1 << 64) - 1
BITS = 17
N = 60000

def main():
    shift = 64 - BITS
    mask = (1 << BITS) - 1
    table = array("q", bytes(16 << BITS))
    x = 3
    keys = []
    for _ in range(N):
        x = (x * 6364136223846793005 + 1442695040888963407) & M64
        keys.append((x - (1 << 64) if x >> 63 else x) | 1)
    for k in keys:
        i = ((k * 0x9E3779B97F4A7C15) & M64) >> shift
        while table[2 * i] and table[2 * i] != k:
            i = (i + 1) & mask
        table[2 * i] = k
        table[2 * i + 1] = k >> 7
    acc = 0
    for k in keys:
        i = ((k * 0x9E3779B97F4A7C15) & M64) >> shift
        while table[2 * i] != k:
            i = (i + 1) & mask
        acc += table[2 * i + 1]
    misses = 0
    for k in keys:
        k += 1
        i = ((k * 0x9E3779B97F4A7C15) & M64) >> shift
        while table[2 * i]:
            if table[2 * i] == k:
                break
            i = (i + 1) & mask
        else:
            misses += 1
    print(misses, acc & M64)

main()
