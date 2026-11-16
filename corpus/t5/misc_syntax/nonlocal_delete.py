# tier: 5
# features: misc_syntax, syntax
# expect: stdout
def outer():
 x = 3
 def inner():
  nonlocal x
  print(x)
  del x
 inner()
 try: print(x)
 except NameError as e: print(type(e).__name__)
outer()
