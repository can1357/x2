# tier: 6
# features: builtin_functions, builtins, pow, print, type
# expect: stdout
print(pow(2, 100), pow(2, -3), pow(3, -1, 11), pow(2, 5, -7))
for args in [(2, -1, 4), (2, 3, 0)]:
    try:
        pow(*args)
    except ValueError as e:
        print(type(e).__name__)
