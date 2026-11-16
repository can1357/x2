# tier: 7
# features: kernel, str, formatting
# expect: stdout
def main():
    total = 0
    chars = 0
    words = ("alpha", "beta", "gamma", "delta")
    for i in range(193):
        a = words[i % 4]
        b = words[(i + 1) % 4]
        first = f"{a}:{i % 100}:{b}"
        second = "-".join((a, b, "end"))
        third = "%s/%02d/%s" % (b, i % 100, a)
        fourth = a + ":" + b + "!"
        total += len(first) + len(second) + len(third) + len(fourth)
        chars += ord(first[0]) + ord(second[-1]) + ord(third[2]) + ord(fourth[-1])
    print(total, chars)
    print(first, fourth)


main()
