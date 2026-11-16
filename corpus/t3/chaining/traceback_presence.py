# tier: 3
# features: chaining
# expect: stdout
e = ValueError('x')
print(e.__traceback__ is None)
try: raise e
except ValueError as caught:
    print(caught.__traceback__ is None)
    print(caught.__traceback__.tb_next is None)
