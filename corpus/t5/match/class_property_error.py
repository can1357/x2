# tier: 5
# features: match, match_class
# expect: stdout
class P:
 @property
 def x(self): raise ValueError('broken')
try:
 match P():
  case P(x=x): print(x)
except Exception as e: print(type(e).__name__)
