# tier: 1
# features: formatting, format, float
# expect: stdout
for spec in ("+010.2f", " 10.2f", "*=10.2f", "^12.2f", "z.1f"):
    print(spec, repr(format(-0.01, spec)), repr(format(1.25, spec)))
