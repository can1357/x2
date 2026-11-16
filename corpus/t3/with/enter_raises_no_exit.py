# tier: 3
# features: with
# expect: stdout
class Manager:
    def __enter__(self):
        print('enter')
        raise ValueError('enter')
    def __exit__(self, *args): print('wrong exit')
try:
    with Manager(): print('wrong body')
except ValueError as e: print(e.args)
