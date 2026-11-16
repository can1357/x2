# tier: 5
# features: tstrings, pep750
# expect: stdout
class C:
 def __repr__(self):
  print('repr called')
  return 'C'
c = C()
template = t"{c!r}"
print('created')
i = template.interpolations[0]
print(i.value is c, i.conversion)
print(repr(i.value))
