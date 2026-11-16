# tier: 3
# features: raise
# expect: stdout
class Problem(Exception):
    def __init__(self, value):
        self.value = value
        super().__init__('stored', value)
    def __str__(self): return 'problem:' + str(self.value)
try: raise Problem(42)
except Problem as e: print(str(e), e.args, repr(e))
