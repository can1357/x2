# tier: 3
# features: try_except
# expect: stdout
for i in range(4):
    try: raise ValueError(i)
    except ValueError as e:
        print(e.args)
        if i == 0: continue
        break
    print('wrong')
print('done', i)
