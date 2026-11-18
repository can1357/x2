# tier: 6
# features: contextvars
# expect: stdout
# Context.run of Python functions (ADR 0121: a frame of the caller's driver): arguments and
# result, the variable inside and after, an exception leaving the function with the context
# restored and the traceback's frames, running an entered context, recursion, a generator
# function, and the frames below the function.
import contextvars, sys
var = contextvars.ContextVar('var', default='outer')
def body(a, b):
    var.set((a, b))
    return var.get(), sys._getframe(1).f_code.co_name
def fails(x):
    var.set('inside')
    raise ValueError(x)
def reenter(ctx):
    return ctx.run(body, 1, 2)
def depth(n):
    return 0 if n == 0 else 1 + depth(n - 1)
def gen(n):
    yield from range(n)
def caller():
    ctx = contextvars.copy_context()
    out = [ctx.run(body, 1, 2), ctx[var], var.get()]
    try:
        ctx.run(fails, 'x')
    except ValueError as e:
        tb, names = e.__traceback__, []
        while tb is not None:
            names.append(tb.tb_frame.f_code.co_name)
            tb = tb.tb_next
        out.append((e.args, names, var.get(), ctx[var]))
    try:
        ctx.run(reenter, ctx)
    except RuntimeError as e:
        out.append(str(e).split(':')[0])
    out.append(ctx.run(depth, 50))
    out.append(list(ctx.run(gen, 3)))
    total = 0
    for i in range(500):
        total += ctx.run(depth, i % 5)
    out.append(total)
    return out
print(caller(), var.get())
