# tier: 6
# features: int_float_methods, float, hex, fromhex
# expect: stdout
for x in [0.0, -0.0, 1.5, 2**-1074, float("inf"), float("nan")]:
    print(x.hex(), float.fromhex(x.hex()).hex())
for s in ["  -0x1.8p+2  ", "1", "0x.8p0", "-infinity"]:
    print(float.fromhex(s).hex())
