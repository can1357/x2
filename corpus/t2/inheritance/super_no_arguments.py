# tier: 2
# features: inheritance, mro, super
# expect: stdout
def f(): return super()
try: f()
except Exception as e: print(type(e).__name__)
