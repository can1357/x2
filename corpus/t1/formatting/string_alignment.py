# tier: 1
# features: formatting, format, str
# expect: stdout
s = "é😀中"
for spec in ("8", "<8", ">8", "^8", "*^8", ".2", "8.2s", "😀^8"):
    print(spec, repr(format(s, spec)))
