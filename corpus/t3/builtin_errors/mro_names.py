# tier: 3
# features: builtin_errors
# expect: stdout
for cls in (KeyError, UnboundLocalError, ZeroDivisionError, SystemExit, ExceptionGroup):
    print(cls.__name__, [base.__name__ for base in cls.__mro__])
