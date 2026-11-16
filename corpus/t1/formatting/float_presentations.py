# tier: 1
# features: formatting, format, float
# expect: stdout
for spec in (".2f", ".2e", ".2E", ".3g", ".3G", ".1%", "#.0f", "#.3g"):
    print(spec, format(1234.5, spec), format(-0.0, spec))
