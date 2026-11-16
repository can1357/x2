# tier: 1
# features: control, assert
# expect: stdout
def message():
    print('message')
    return 'detail'
assert True, message()
try:
    assert False, message()
except AssertionError as e:
    print(type(e).__name__, e.args)
try:
    assert False
except AssertionError as e:
    print(type(e).__name__, e.args)
