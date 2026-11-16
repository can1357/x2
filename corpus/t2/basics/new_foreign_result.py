# tier: 2
# features: basics
# expect: stdout
class C:
    def __new__(cls): return 17
    def __init__(self): print('unexpected')
x = C()
print(x, type(x).__name__)
