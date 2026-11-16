# tier: 3
# features: groups
# expect: stdout
for items in ([], [42], [KeyboardInterrupt()]):
    try: ExceptionGroup('g', items)
    except Exception as e: print(type(e).__name__)
