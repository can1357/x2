# tier: 5
# features: match, match_class
# expect: stdout
class P:
 __match_args__ = ('y', 'x')
 def __init__(self): self.x, self.y = 1, 2
match P():
 case P(a, b): print(a, b)
