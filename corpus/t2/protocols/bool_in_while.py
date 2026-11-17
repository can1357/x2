# tier: 2
# features: dunders, bool, control_flow
# expect: stdout
class Countdown:
    def __init__(self, n):
        self.n = n
    def __bool__(self):
        self.n -= 1
        print("check", self.n)
        return self.n > 0

c = Countdown(3)
while c:
    print("body", c.n)
print(type(Countdown(1) and "and-right").__name__)
print(bool(Countdown(5) or "or-right"))
x = Countdown(2)
print("ternary", "yes" if x else "no")
print([i for i in range(3) if Countdown(i)])
