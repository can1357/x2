# tier: 1
# features: functions, return
# expect: stdout
def empty():
    pass
def early(x):
    if x:
        return
    print('fallthrough')
print(empty(), early(True), early(False))
