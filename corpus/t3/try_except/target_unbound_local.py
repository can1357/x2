# tier: 3
# features: try_except
# expect: stdout
def f():
    e = 'before'
    try: raise ValueError
    except ValueError as e: pass
    try: return e
    except UnboundLocalError as exc: print(type(exc).__name__)
f()
