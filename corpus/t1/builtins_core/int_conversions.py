# tier: 1
# features: builtins_core, int
# expect: stdout
for x in ['  -12  ', '+0', '1_000']:
    print(int(x))
print(int('ff', 16), int('0b101', 0), int(-3.9), int(True))
