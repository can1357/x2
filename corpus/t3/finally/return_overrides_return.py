# tier: 3
# features: finally
# expect: stdout
def f():
    try: return 'body'
    finally: return 'cleanup'
print(f())
