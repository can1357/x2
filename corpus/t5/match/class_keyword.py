# tier: 5
# features: match, match_class
# expect: stdout
class P:
 x = 4
match P():
 case P(x=x): print(x)
match P():
 case P(absent=x): print('bad')
 case _: print('missing')
