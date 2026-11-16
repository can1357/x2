# tier: 2
# features: slots
# expect: stdout
try:
    class C:
        __slots__ = ('x',)
        x = 2
except Exception as e: print(type(e).__name__)
