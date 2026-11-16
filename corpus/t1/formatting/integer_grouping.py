# tier: 1
# features: formatting, format, int
# expect: stdout
for n in (0, 1234567, -1234567):
    print(format(n, ",d"), format(n, "_d"), format(n, "#_x"), format(n, "_b"))
