# tier: 1
# features: strings, str, format
# expect: stdout
print("{1}:{0}:{1}".format("a", "b"))
print("{x[1]}:{x[0]}".format(x=["é", "😀"]))
print("{{{name}}}".format(name="ok"))
