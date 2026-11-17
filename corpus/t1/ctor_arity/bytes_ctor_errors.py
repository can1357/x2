# tier: 1
# features: builtins, bytes, errors
# expect: stdout
for args in [(), (3,), ("abc",), ("abc", "ascii"), ([1, 256],), ([1, -1],), (-1,), (1.5,),
             ("é", "ascii"), ("é", "ascii", "ignore"), (b"x", "ascii"), ([1, "a"],)]:
    for ctor in (bytes, bytearray):
        try:
            print(ctor.__name__, args, ctor(*args))
        except (TypeError, ValueError) as error:
            print(ctor.__name__, args, type(error).__name__ + ":", error)
