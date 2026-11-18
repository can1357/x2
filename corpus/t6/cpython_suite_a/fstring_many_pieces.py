# tier: 6
# features: fstring, compile
# expect: stdout
# f-strings with more pieces than one register window still compile
# (test_fstring.test_many_expressions).
def build(n, extra=""):
    return "f'" + "{x} " * n + extra + "'"


x = "X"
width = 1
print(all(eval(build(i)) == (x + " ") * i for i in range(250, 260)))
big = eval(build(255) * 256)
print(len(big), big == (x + " ") * (255 * 256))
print(eval(build(253, "{x:{width}} ")) == (x + " ") * 254)
print(eval("f'{1}' 'x' 'y'" * 1024) == "1xy" * 1024)
print(len(eval("f'" + "{x}" * 9000 + "'")))
