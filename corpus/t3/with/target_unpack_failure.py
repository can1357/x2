# tier: 3
# features: with
# expect: stdout
class Manager:
    def __enter__(self): return (1,)
    def __exit__(self, typ, value, tb):
        print(typ.__name__)
        return True
with Manager() as (a, b): print('wrong')
print('after')
