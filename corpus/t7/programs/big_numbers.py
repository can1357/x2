# tier: 7
# features: program, int, arithmetic, recursion
# expect: stdout
def factorial(n):
    value = 1
    for k in range(2, n + 1):
        value *= k
    return value

def fibonacci(n):
    if n == 0:
        return 0, 1
    a, b = fibonacci(n // 2)
    c, d = a * (2 * b - a), a * a + b * b
    return (d, c + d) if n % 2 else (c, d)

def modular(base, exponent, modulus):
    result = 1 % modulus
    base %= modulus
    while exponent:
        if exponent & 1:
            result = result * base % modulus
        base = base * base % modulus
        exponent >>= 1
    return result

for n in (0, 1, 20, 100):
    value = factorial(n)
    print('factorial', n, value, len(str(value)))
f, next_f = fibonacci(1200)
print('fib', f)
print('digits', len(str(f)), 'cassini', next_f * (next_f - f) - f * f)
for base, exponent, modulus in [(0, 0, 1), (-2, 127, 2**89 - 1),
                                 (2**80 + 3, 193, 10**40 + 7)]:
    value = modular(base, exponent, modulus)
    print('mod', value, value == pow(base, exponent, modulus))
print('division', divmod(-factorial(30), 2**46 + 1))
