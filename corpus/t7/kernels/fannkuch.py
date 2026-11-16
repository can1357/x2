# tier: 7
# features: kernel, list, slicing, permutations
# expect: stdout
def fannkuch(n):
    perm = list(range(n))
    count = list(range(1, n + 1))
    maximum = checksum = index = 0
    r = n
    while True:
        while r != 1:
            count[r - 1] = r
            r -= 1
        work = perm[:]
        flips = 0
        while work[0]:
            k = work[0] + 1
            work[:k] = work[:k][::-1]
            flips += 1
        maximum = max(maximum, flips)
        checksum += flips if index % 2 == 0 else -flips
        while True:
            if r == n:
                return checksum, maximum
            first = perm[0]
            for i in range(r):
                perm[i] = perm[i + 1]
            perm[r] = first
            count[r] -= 1
            if count[r] > 0:
                break
            r += 1
        index += 1


def main():
    checksum = maximum = 0
    for _ in range(2):
        repeated_checksum, repeated_maximum = fannkuch(5)
        checksum += repeated_checksum
        maximum = max(maximum, repeated_maximum)
    print(checksum)
    print(maximum)


main()
