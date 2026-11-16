# tier: 1
# features: formatting, format, float
# expect: stdout
for x in (float("inf"), -float("inf"), float("nan")):
    print(format(x, "+010f"), format(x, "F"), format(x, "^12G"))
