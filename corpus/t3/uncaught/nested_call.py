# tier: 3
# features: uncaught
# expect: error: ValueError
def inner(): raise ValueError('deep')
def middle(): inner()
def outer(): middle()
print('before')
outer()
