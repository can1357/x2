# tier: 1
# features: formatting, format, float
# expect: stdout
print(format(1234567.875, ",.2f"), format(1234567.875, "_.3f"))
print(format(1234.56789, ",.5_f"), format(1234.56789, "_.5_f"))
