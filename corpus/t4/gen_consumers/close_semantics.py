# tier: 4
# features: generators, close, finally
# expect: stdout
def g():
    try:
        yield 1
        yield 2
    finally:
        print("cleanup")

gen = g()
print(next(gen))
print(gen.close(), gen.close())
gen = g()
gen.close()
print("closed unstarted: no cleanup line above")
def returns_on_close():
    try:
        yield 1
    except GeneratorExit:
        return "close value"
r = returns_on_close()
next(r)
print(r.close())
def yields_on_close():
    try:
        yield 1
    except GeneratorExit:
        yield 2
y = yields_on_close()
next(y)
try:
    y.close()
except RuntimeError as error:
    print("RuntimeError:", error)
