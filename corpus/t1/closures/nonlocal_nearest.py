# tier: 1
# features: closures, closure, nonlocal
# expect: stdout
def outer():
    x = 'outer'
    def middle():
        x = 'middle'
        def inner():
            nonlocal x
            x = 'changed'
        inner()
        print(x)
    middle()
    print(x)
outer()
