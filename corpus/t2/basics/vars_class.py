# tier: 2
# features: basics
# expect: stdout
class C: x = 2
print(vars(C)['x'], type(vars(C)).__name__)
try: vars(C)['x'] = 3
except Exception as e: print(type(e).__name__)
