# tier: 3
# features: py315, sentinel, uncaught
# expect: error: TypeError
# sentinel cannot be subclassed.
MARK = sentinel("MARK")
print(MARK)
class Special(sentinel):
    pass
