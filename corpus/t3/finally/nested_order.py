# tier: 3
# features: finally
# expect: stdout
try:
    try:
        try: print('body')
        finally: print('inner')
    finally: print('middle')
finally: print('outer')
