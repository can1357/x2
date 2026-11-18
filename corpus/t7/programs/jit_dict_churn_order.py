# tier: 7
# features: jit, dict
# expect: stdout

# Insertion, replacement and deletion in hot loops (the JIT's dict store and delete
# helpers): the order after deletes and re-inserts, growth while filling, a string table
# turning general, and deletes of absent keys.
names = tuple("key" + str(i) for i in range(40))


def churn(round_number):
    integers = {}
    strings = {}
    for i in range(40):
        integers[i] = i + round_number
        strings[names[i]] = i
    for i in range(0, 40, 3):
        del integers[i]
        del strings[names[i]]
    for i in range(0, 40, 6):
        integers[i] = -i
        strings[names[i]] = -i
    return integers, strings


for round_number in range(300):
    integers, strings = churn(round_number)
print(list(integers.items())[:12], len(integers))
print(list(strings)[:12], len(strings))
print(list(reversed(strings.values()))[:8])

mixed = {}
for i in range(200):
    mixed[names[i % 40]] = i
    if i % 7 == 0:
        mixed[i] = i
    if i % 11 == 0 and i in mixed:
        del mixed[i]
print(list(mixed.items())[-8:], len(mixed))

missing = 0
table = {1: 1, 2: 2}
for i in range(300):
    try:
        del table[i % 5 + 3]
    except KeyError as error:
        missing += error.args[0]
print(missing, table)

same = {}
for i in range(300):
    same[1.0] = i
    same[True] = -i
    del same[1]
    same[1] = i
print(same)
