# tier: 2
# features: basics
# expect: stdout
class C:
    def __init__(self): return 3
try: C()
except Exception as e: print(type(e).__name__)
