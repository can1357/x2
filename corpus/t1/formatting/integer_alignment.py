# tier: 1
# features: formatting, format, int
# expect: stdout
for spec in ("8d", "<8d", "^8d", "=8d", "08d", "+08d", " 8d", "0=8d"):
    print(spec, repr(format(-42, spec)), repr(format(42, spec)))
