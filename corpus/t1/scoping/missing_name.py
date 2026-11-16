# tier: 1
# features: scoping, nameerror
# expect: stdout
def f():
    return absent_name
try:
    f()
except NameError as e:
    print(type(e).__name__)
