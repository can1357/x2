# tier: 7
# features: kernel, comprehensions, slicing, set
# expect: stdout
def main():
    total = 0
    for round_number in range(3):
        values = [i * i + round_number % 17 for i in range(20) if i % 3]
        mapping = {i: value % 137 for i, value in enumerate(values) if value % 2}
        unique = {value % 73 for value in values if value % 5}
        nested = [[a + b for b in range(4) if (a + b) % 3] for a in range(4)]
        ordered = sorted(unique)
        sliced = values[2:-2:3]
        total += sum(values) + min(values) + max(values)
        total += sum(mapping.values()) + sum(ordered[1::2]) + sum(sliced)
        total += sum(sum(row) for row in nested)
    print(total)
    print(len(values), len(mapping), len(unique), ordered[:5])


main()
