# tier: 5
# features: match, match_class
# expect: stdout
class P:
 __match_args__ = ('x',)
 x = 1
try:
 match P():
  case P(a, x=b): print(a, b)
except Exception as e: print(type(e).__name__)
