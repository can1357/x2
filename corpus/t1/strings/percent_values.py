# tier: 1
# features: strings, str, format
# expect: stdout
print("%s|%r|%a" % ("é", "é", "é"))
print("%+06d|%#x|%.2f|%%" % (-12, 255, 1.25))
