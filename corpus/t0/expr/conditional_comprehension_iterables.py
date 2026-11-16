a = [x for x in (left if test else right)]
b = {x for x in (lambda: source)()}
c = {x: x for x in (first, *rest)}
d = (x for x in (left or right))
e = [x if x else fallback for x in source]
