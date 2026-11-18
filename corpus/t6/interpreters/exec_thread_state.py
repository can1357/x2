# tier: 6
# features: py315, interpreters, contextvars, threading
# expect: stdout
# Every exec into a subinterpreter runs on a thread state made for it (CPython's
# _PyXI_Enter): context variables, thread-local data and the decimal context start afresh,
# module globals stay.
from concurrent import interpreters

interp = interpreters.create()
interp.exec("""
import contextvars, decimal, threading
var = contextvars.ContextVar("var", default=0)
var.set(5)
local = threading.local()
local.x = 1
decimal.getcontext().prec = 7
print("first", var.get(), local.x, decimal.getcontext().prec)
""")
interp.exec("""
print("second", var.get(), hasattr(local, "x"), decimal.getcontext().prec)
print("same thread", threading.get_ident() == threading.main_thread().ident)
var.set(9)
""")
interp.exec("print('third', var.get(), 'var' in globals())")

interp.close()
