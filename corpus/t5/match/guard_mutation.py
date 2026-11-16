# tier: 5
# features: match, guard
# expect: stdout
subject = [1]
def guard():
 subject.append(2)
 return False
match subject:
 case [x] if guard(): print('bad')
 case [a, b]: print(a, b)
print(x)
