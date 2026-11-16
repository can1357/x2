# tier: 1
# features: formatting, format, int
# expect: stdout
print(format(65, "c"), format(0x1f600, "c"), repr(format(0, "c")))
print(format(True, "d"), format(False, "f"), format(True, ""))
