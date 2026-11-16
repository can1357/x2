# tier: 5
# features: match, guard
# expect: stdout
x = 'old'
match [7]:
 case [x] if False: print('bad')
 case _: print('fallback', x)
print(x)
