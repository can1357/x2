# tier: 5
# features: annotations, pep649, pep749
# expect: stdout
def mark():
 print('class annotation')
 return str
class C:
 x: mark()
print('defined')
print(C.__annotations__)
print(C.__annotations__)
