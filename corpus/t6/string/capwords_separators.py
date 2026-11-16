# tier: 6
# features: string
# expect: stdout
from string import capwords
print(repr(capwords('  héLLo\tWORLD\n  ')))
print(capwords('one--TWO--three', '--'))
print(repr(capwords(' a  B ', ' ')))
print(capwords(''))
