# tier: 1
# features: truthiness, len
# expect: stdout
class Sized:
    def __len__(self):
        print('len called')
        return 0
print(bool(Sized()))
if Sized():
    print('bad')
else:
    print('false')
