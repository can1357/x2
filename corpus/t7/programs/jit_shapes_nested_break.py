# tier: 7
# features: jit, loops, control_flow
# expect: stdout
# Nested hot loops with early break, continue and return (trace exits at every depth).


def first_divisor(n):
    d = 2
    while d * d <= n:
        if n % d == 0:
            return d
        d += 1
    return n


def count_primes(limit):
    count = 0
    for n in range(2, limit):
        if first_divisor(n) == n:
            count += 1
    return count


def find_pair(target, limit):
    for a in range(1, limit):
        for b in range(a, limit):
            if a * a + b * b == target:
                return a, b
            if a * a + b * b > target:
                break
    return None


def grid_walk(width, height):
    total = 0
    for y in range(height):
        for x in range(width):
            if (x ^ y) & 7 == 0:
                continue
            if x > y * 3:
                break
            total += x * y + 1
    return total


print(count_primes(3000))
print([find_pair(t, 400) for t in (25, 65, 1000, 4225, 999, 50000)])
print(grid_walk(400, 400))
checksum = 0
for i in range(5000):
    for j in range(10):
        if (i + j) % 7 == 3:
            break
        checksum = (checksum * 31 + i * j) % 1000003
    else:
        checksum += 1
print(checksum)
outer = 0
while True:
    outer += 1
    inner = 0
    while inner < outer:
        inner += 2
        if inner % 50 == 0:
            break
    if outer >= 1200:
        break
print(outer, inner)
