# tier: 5
# features: misc_syntax, syntax
# expect: stdout
class C:
 def __getitem__(self, key):
  print(key)
  return 'result'
c = C()
print(c[*[1, 2]])
print(c[0, *[], 3])
