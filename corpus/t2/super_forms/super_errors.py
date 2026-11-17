# tier: 2
# features: super, errors
# expect: stdout
class A:
    pass

class B(A):
    pass

for args in [(B, 1), (B, A()), (1, B()), (B, A)]:
    try:
        super(*args)
        print("ok", args[0].__name__ if isinstance(args[0], type) else args[0])
    except TypeError as error:
        print("TypeError:", error)

try:
    super(B, B()).missing
except AttributeError as error:
    print("AttributeError:", error)

print(super(B, B()).__class__.__name__)
