# tier: 3
# features: finally
# expect: stdout
for i in range(3):
    try:
        print(i)
        break
    finally: print('cleanup', i)
else: print('wrong')
print('after')
