# splitmix64 over a counter: 64-bit multiply, xor, shift and mask, as hash functions and
# PRNGs written in Python do; every intermediate exceeds 2**46 and the products 2**64.
M64 = (1 << 64) - 1
N = 250000

def main():
    x = 0
    acc = 0
    for _ in range(N):
        x = (x + 0x9E3779B97F4A7C15) & M64
        z = ((x ^ (x >> 30)) * 0xBF58476D1CE4E5B9) & M64
        z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & M64
        acc = (acc + (z ^ (z >> 31))) & M64
    print(acc)

main()
