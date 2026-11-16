# tier: 5
# features: annotations, pep649, pep749
# expect: stdout
def f(x: Missing): pass
try: print(f.__annotations__)
except NameError as e: print(type(e).__name__)
Missing = int
print(f.__annotations__)
