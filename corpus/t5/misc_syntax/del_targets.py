# tier: 5
# features: misc_syntax, syntax
# expect: stdout
class C:
 value = 1
c = C()
c.value = 2
a = [0, 1, 2, 3]
del c.value, a[1:3]
print(c.value, a)
x = 4
del x
try: print(x)
except NameError as e: print(type(e).__name__)
