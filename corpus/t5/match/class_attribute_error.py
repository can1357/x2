# tier: 5
# features: match, match_class
# expect: stdout
class P:
 @property
 def x(self):
  print('get')
  raise AttributeError('absent')
match P():
 case P(x=x): print('bad')
 case _: print('fallthrough')
