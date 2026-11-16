# tier: 5
# features: misc_syntax, syntax
# expect: stdout
class C:
 def __init__(self, n): self.n = n
 def __enter__(self):
  print('enter', self.n)
  return self.n
 def __exit__(self, *args): print('exit', self.n)
with (
 C(1) as a,
 C(2) as b,
): print(a, b)
