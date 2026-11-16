# tier: 7
# features: program, recursion, closures, dict, exceptions
# expect: stdout
def parse(source):
    tokens = source.replace('(', ' ( ').replace(')', ' ) ').split()
    def read():
        if not tokens:
            raise SyntaxError('unexpected end')
        token = tokens.pop(0)
        if token == '(':
            result = []
            while tokens and tokens[0] != ')':
                result.append(read())
            if not tokens:
                raise SyntaxError('unclosed list')
            tokens.pop(0)
            return result
        if token == ')':
            raise SyntaxError('unexpected close')
        try:
            return int(token)
        except ValueError:
            return token
    result = read()
    if tokens:
        raise SyntaxError('trailing expression')
    return result

class Env(dict):
    def __init__(self, values=(), parent=None):
        super().__init__(values)
        self.parent = parent

    def lookup(self, key):
        if key in self:
            return self[key]
        if self.parent is not None:
            return self.parent.lookup(key)
        raise NameError(key)

def evaluate(expr, env):
    if isinstance(expr, int):
        return expr
    if isinstance(expr, str):
        return env.lookup(expr)
    op, *args = expr
    if op == 'quote':
        return args[0]
    if op == 'if':
        condition, yes, no = args
        return evaluate(yes if evaluate(condition, env) else no, env)
    if op == 'define':
        name, value = args
        env[name] = evaluate(value, env)
        return name
    if op == 'lambda':
        names, body = args
        def call(*values):
            if len(values) != len(names):
                raise TypeError('arity')
            return evaluate(body, Env(zip(names, values), env))
        return call
    function = evaluate(op, env)
    return function(*(evaluate(arg, env) for arg in args))

env = Env({'+': lambda a, b: a + b, '-': lambda a, b: a - b,
           '*': lambda a, b: a * b, '=': lambda a, b: a == b})
for source in ('(define fact (lambda (n) (if (= n 0) 1 (* n (fact (- n 1))))))',
               '(fact 8)', '(define make-adder (lambda (x) (lambda (y) (+ x y))))',
               '(define add7 (make-adder 7))', '(add7 -2)',
               '(quote (a (b 3)))', '(if 1 9 missing)', '(+ 1)', 'missing', '(+ 2'):
    try:
        tree = parse(source)
        print(source, tree, evaluate(tree, env))
    except (SyntaxError, NameError, TypeError) as error:
        print(source, type(error).__name__)
