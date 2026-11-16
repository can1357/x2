# tier: 3
# features: try_except
# expect: stdout
for cls in (SystemExit, KeyboardInterrupt, GeneratorExit):
    try:
        try: raise cls
        except Exception: print('wrong')
        except: print('bare', cls.__name__)
    finally:
        print('done')
