a = left if test else middle if other else right
b = (left if test else middle) if other else right
c = left if (test if inner else other) else right
d = lambda x: x if x else None
e = (lambda: left) if test else (lambda: right)
