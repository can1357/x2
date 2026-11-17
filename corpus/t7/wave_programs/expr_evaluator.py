# tier: 7
# features: programs, operators, dunders, classes
# expect: stdout
"""Symbolic expressions with operator overloading, simplification and evaluation."""


class Expr:
    def __add__(self, other):
        return Add(self, wrap(other))

    def __radd__(self, other):
        return Add(wrap(other), self)

    def __sub__(self, other):
        return Add(self, Mul(Const(-1), wrap(other)))

    def __rsub__(self, other):
        return Add(wrap(other), Mul(Const(-1), self))

    def __mul__(self, other):
        return Mul(self, wrap(other))

    def __rmul__(self, other):
        return Mul(wrap(other), self)

    def __pow__(self, exponent):
        return Pow(self, wrap(exponent))

    def __neg__(self):
        return Mul(Const(-1), self)

    def __eq__(self, other):
        return type(self) is type(other) and self.key() == other.key()

    def __hash__(self):
        return len(repr(self))


def wrap(value):
    if isinstance(value, Expr):
        return value
    if isinstance(value, (int, float)):
        return Const(value)
    raise TypeError(f"cannot use {type(value).__name__} in an expression")


class Const(Expr):
    def __init__(self, value):
        self.value = value

    def key(self):
        return self.value

    def eval(self, env):
        return self.value

    def simplify(self):
        return self

    def __repr__(self):
        return repr(self.value)


class Var(Expr):
    def __init__(self, name):
        self.name = name

    def key(self):
        return self.name

    def eval(self, env):
        try:
            return env[self.name]
        except KeyError:
            raise NameError(f"unbound variable {self.name!r}") from None

    def simplify(self):
        return self

    def __repr__(self):
        return self.name


class Binary(Expr):
    symbol = "?"

    def __init__(self, left, right):
        self.left = left
        self.right = right

    def key(self):
        return (self.left.key(), self.right.key())

    def __repr__(self):
        return f"({self.left!r} {self.symbol} {self.right!r})"


class Add(Binary):
    symbol = "+"

    def eval(self, env):
        return self.left.eval(env) + self.right.eval(env)

    def simplify(self):
        left, right = self.left.simplify(), self.right.simplify()
        if isinstance(left, Const) and isinstance(right, Const):
            return Const(left.value + right.value)
        if left == Const(0):
            return right
        if right == Const(0):
            return left
        if left == right:
            return Mul(Const(2), left).simplify()
        return Add(left, right)


class Mul(Binary):
    symbol = "*"

    def eval(self, env):
        return self.left.eval(env) * self.right.eval(env)

    def simplify(self):
        left, right = self.left.simplify(), self.right.simplify()
        if isinstance(left, Const) and isinstance(right, Const):
            return Const(left.value * right.value)
        if Const(0) in (left, right):
            return Const(0)
        if left == Const(1):
            return right
        if right == Const(1):
            return left
        return Mul(left, right)


class Pow(Binary):
    symbol = "**"

    def eval(self, env):
        return self.left.eval(env) ** self.right.eval(env)

    def simplify(self):
        base, exponent = self.left.simplify(), self.right.simplify()
        if exponent == Const(0):
            return Const(1)
        if exponent == Const(1):
            return base
        if isinstance(base, Const) and isinstance(exponent, Const):
            return Const(base.value ** exponent.value)
        return Pow(base, exponent)


def derivative(expr, name):
    if isinstance(expr, Const):
        return Const(0)
    if isinstance(expr, Var):
        return Const(1 if expr.name == name else 0)
    if isinstance(expr, Add):
        return derivative(expr.left, name) + derivative(expr.right, name)
    if isinstance(expr, Mul):
        return derivative(expr.left, name) * expr.right + expr.left * derivative(expr.right, name)
    if isinstance(expr, Pow) and isinstance(expr.right, Const):
        return expr.right * expr.left ** (expr.right.value - 1) * derivative(expr.left, name)
    raise NotImplementedError(type(expr).__name__)


x, y = Var("x"), Var("y")
exprs = [x + 0, 2 * x * 1, x * x + x * x, (x + y) ** 2, 3 - x, -(x + 1), x ** 0 + y ** 1, 0 * y + 5]
for e in exprs:
    print(repr(e), "=>", repr(e.simplify()), "=", e.eval({"x": 3, "y": 4}))
d = derivative(x ** 3 + 2 * x * y + 7, "x")
print(repr(d.simplify()), d.eval({"x": 2, "y": 5}))
print(len({x + y, x + y, y + x}), x + y == x + y, (x + y) == (y + x))
for bad in [lambda: x + "s", lambda: (x + y).eval({"x": 1}), lambda: derivative(x ** y, "x")]:
    try:
        bad()
    except (TypeError, NameError, NotImplementedError) as error:
        print(type(error).__name__ + ":", error)
