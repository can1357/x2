# tier: 2
# features: super, staticmethod, errors
# expect: stdout
class A:
    @staticmethod
    def f():
        try:
            return super().f()
        except RuntimeError as error:
            return f"RuntimeError: {error}"

print(A.f())

def outside():
    try:
        super()
    except RuntimeError as error:
        print("RuntimeError:", error)

outside()
