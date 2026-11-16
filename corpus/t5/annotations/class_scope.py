# tier: 5
# features: annotations, pep649, pep749
# expect: stdout
class C:
 Kind = int
 value: Kind
 def method(self, x: Kind): pass
print(C.__annotations__)
print(C.method.__annotations__)
