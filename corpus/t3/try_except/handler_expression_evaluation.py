# tier: 3
# features: try_except
# expect: stdout
def handler():
    print('evaluate')
    return ValueError
try:
    print('success')
except handler(): print('wrong')
try: raise ValueError
except handler(): print('caught')
