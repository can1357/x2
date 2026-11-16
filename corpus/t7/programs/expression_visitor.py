# tier: 7
# features: program, classes, inheritance, recursion, visitor
# expect: stdout
class Expr:
    def accept(self, visitor):
        return getattr(visitor, 'visit_' + type(self).__name__)(self)

class Number(Expr):
    def __init__(self, value):
        self.value = value

class Variable(Expr):
    def __init__(self, name):
        self.name = name

class Binary(Expr):
    def __init__(self, op, left, right):
        self.op, self.left, self.right = op, left, right

class Evaluator:
    def __init__(self, env):
        self.env = env

    def visit_Number(self, node):
        return node.value

    def visit_Variable(self, node):
        return self.env[node.name]

    def visit_Binary(self, node):
        left, right = node.left.accept(self), node.right.accept(self)
        if node.op == '+':
            return left + right
        if node.op == '*':
            return left * right
        raise ValueError(node.op)

class Formatter:
    def visit_Number(self, node):
        return str(node.value)

    def visit_Variable(self, node):
        return node.name

    def visit_Binary(self, node):
        return '(' + node.left.accept(self) + node.op + node.right.accept(self) + ')'

class Simplifier:
    def visit_Number(self, node):
        return node

    def visit_Variable(self, node):
        return node

    def visit_Binary(self, node):
        left, right = node.left.accept(self), node.right.accept(self)
        if isinstance(left, Number) and isinstance(right, Number):
            return Number(Binary(node.op, left, right).accept(Evaluator({})))
        if isinstance(right, Number) and right.value == 0 and node.op == '+':
            return left
        return Binary(node.op, left, right)

tree = Binary('+', Binary('*', Binary('+', Number(2), Number(3)), Variable('x')), Number(0))
simple = tree.accept(Simplifier())
print('tree', tree.accept(Formatter()))
print('simple', simple.accept(Formatter()))
for x in (-2, 0, 2**80):
    evaluator = Evaluator({'x': x})
    print(x, tree.accept(evaluator), simple.accept(evaluator))
try:
    tree.accept(Evaluator({}))
except KeyError as error:
    print(type(error).__name__)
