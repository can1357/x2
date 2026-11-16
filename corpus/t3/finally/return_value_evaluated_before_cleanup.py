# tier: 3
# features: finally
# expect: stdout
data = []
def f():
    try: return data
    finally:
        data.append('cleanup')
        print('finally')
print(f(), data)
