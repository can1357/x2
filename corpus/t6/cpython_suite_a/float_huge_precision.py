# tier: 6
# features: format, float, str_format
# expect: stdout
# Precisions beyond 65535 digits format exactly (test_format.test_common_format).
for spec in ["%.123456f", "%.70000e", "%#.70000g", "%12.*f"]:
    if "*" in spec:
        text = spec % (123456, 1.0)
    else:
        text = spec % (2.0 / 3.0)
    print(spec, len(text), text[:24], text[-8:])
print(len(format(5e-324, ".100000f")), format(5e-324, ".100000f").rstrip("0")[-6:])
print(len(format(1e300, ".80000e")), format(1e300, ".80000e")[-6:])
print(len(format(0.1, ".70000%")), format(0.1, ".70000%")[-3:])
print(len(f"{1.5:.66000g}"), f"{1.5:#.66000g}"[-4:])
