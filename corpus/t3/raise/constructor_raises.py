# tier: 3
# features: raise
# expect: stdout
class Problem(Exception):
    def __init__(self): raise TypeError('constructor')
try: raise Problem
except TypeError as e: print(e.args)
