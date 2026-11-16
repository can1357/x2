# tier: 5
# features: misc_syntax, syntax
# expect: stdout
x = 1
def f():
 global x
 print(x)
 x = 2
f()
print(x)
