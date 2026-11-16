# tier: 1
# features: truthiness, bool, len
# expect: stdout
class Both:
    def __bool__(self):
        print('bool called')
        return True
    def __len__(self):
        print('bad')
        return 0
print(bool(Both()), not Both())
