# tier: 3
# features: finally
# expect: stdout
for i in range(2):
    try: continue
    finally: print('cleanup', i)
else: print('else')
