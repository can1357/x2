# tier: 3
# features: with
# expect: stdout
class Manager:
    def __init__(self, name): self.name = name
    def __enter__(self):
        print('enter', self.name)
        return self.name
    def __exit__(self, typ, value, tb):
        print('exit', self.name, None if typ is None else typ.__name__)
for i in range(2):
    with Manager(str(i)): continue
print('after')
