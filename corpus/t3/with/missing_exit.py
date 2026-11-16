# tier: 3
# features: with
# expect: stdout
class Manager:
    def __enter__(self): print('wrong enter')
try:
    with Manager(): print('wrong body')
except Exception as e: print(type(e).__name__)
