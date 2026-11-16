# tier: 5
# features: match, patterns
# expect: stdout
def subject():
 print('subject')
 return 2
match subject():
 case 1: print('one')
 case 2: print('two')
