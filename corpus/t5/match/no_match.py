# tier: 5
# features: match, patterns
# expect: stdout
marker = 'before'
match {'a': 1}:
 case [x]: marker = 'bad'
print(marker)
