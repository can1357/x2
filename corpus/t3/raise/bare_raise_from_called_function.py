# tier: 3
# features: raise
# expect: stdout
def again(): raise
try:
    try: raise ValueError('active')
    except ValueError: again()
except ValueError as e: print(e.args)
