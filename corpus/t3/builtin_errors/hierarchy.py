# tier: 3
# features: builtin_errors
# expect: stdout
for child, parent in ((IndexError, LookupError), (KeyError, LookupError), (UnboundLocalError, NameError), (ZeroDivisionError, ArithmeticError), (OverflowError, ArithmeticError), (RecursionError, RuntimeError), (SystemExit, Exception), (KeyboardInterrupt, BaseException), (Exception, BaseException)):
    print(child.__name__, parent.__name__, issubclass(child, parent))
