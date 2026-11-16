# tier: 6
# features: list_methods, list, pop
# expect: stdout
x = [1, 2, 3]
print(x.pop(-2), x)
for x in [[], [1]]:
    try:
        x.pop(3)
    except IndexError as e:
        print(type(e).__name__)
