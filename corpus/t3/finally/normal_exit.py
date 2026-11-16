# tier: 3
# features: finally
# expect: stdout
try: print('body')
finally: print('finally')
print('after')
