# tier: 1
# features: str, jit
# expect: stdout
# Characters of a str iterated in a hot loop compared with one-character constants: ASCII,
# Latin-1 (é, ÿ), a constant outside Latin-1, wide strs whose items are not shared, and
# items from indexing; both operand orders and `!=`.


def count(text):
    quotes = slashes = latin = other = 0
    for char in text:
        if char == '"':
            quotes += 1
        elif "\\" == char:
            slashes += 1
        elif char == "é" or char == "ÿ":
            latin += 1
        elif char != "€":
            other += 1
    return quotes, slashes, latin, other


def indexed(text):
    hits = 0
    for i in range(len(text)):
        hits += (text[i] == "a") + (text[i] == "\x00") * 2
    return hits


def main():
    samples = ['say "hi" \\ é', "ÿÿ€\x00a", "abc\u0101\u20ac\"", "", "a" * 7, '\\"é€']
    total = [0, 0, 0, 0, 0]
    for i in range(3000):
        text = samples[i % len(samples)]
        for k, n in enumerate(count(text)):
            total[k] += n
        total[4] += indexed(text)
    print(total, count('"\\éÿ€x'), indexed("a\x00b"))


main()
