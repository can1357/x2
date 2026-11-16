def main():
    total = 0
    words = ("red", "blue", "green", "blue", "red", "gold", "green", "blue")
    names = tuple("key" + str(i) for i in range(64))
    for round_number in range(75_000):
        integers = {}
        strings = {}
        for i in range(64):
            integers[i] = i + round_number
            strings[names[i]] = i
        for i in range(64):
            integers[i] = integers[i] + 1
            strings[names[i]] = strings[names[i]] + integers[i]
        for i in range(0, 64, 2):
            del integers[i]
            del strings[names[i]]
        for key, value in integers.items():
            total += key + value
        for key, value in strings.items():
            total += len(key) + value
        counts = {}
        for word in words:
            counts[word] = counts.get(word, 0) + 1
        total += counts["blue"] + counts["green"]
    print(total)
    print(sorted(counts.items()))


main()
