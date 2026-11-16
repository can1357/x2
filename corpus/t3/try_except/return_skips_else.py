# tier: 3
# features: try_except
# expect: stdout
def f():
    try: return 'returned'
    except Exception: print('wrong')
    else: print('wrong else')
print(f())
