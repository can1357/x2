# tier: 6
# features: int_float_methods, int, to_bytes
# expect: stdout
for n in [0, 127, 128, 255, -1, -128, -129]:
    for signed in [False, True]:
        try:
            print(n, signed, n.to_bytes(1, "big", signed=signed))
        except OverflowError as e:
            print(type(e).__name__)
print((256).to_bytes(3, "little"), (0).to_bytes(0))
