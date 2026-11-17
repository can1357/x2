import _thread
import builtins
import contextvars
import re
import sys

sys.path.insert(0, sys.argv[1])
import w13_runtime as m

N = m.NULL


def show(label, thunk):
    try:
        result = thunk()
        print(label, "->", repr(result))
    except BaseException as error:
        text = re.sub(r" at 0x[0-9a-f]+", " at 0x...", str(error))
        print(label, "!!", type(error).__name__ + ":", text)


# ---- thread and interpreter state
facts = m.state_facts()
print("state", facts[:7], facts[7] == _thread.get_ident())
show("interp id NULL", m.interp_id_null)
print("gil", m.gil_cycle())
print("locks", m.locks())
show("recursion", lambda: m.recursion(50))
print("limit after", sys.getrecursionlimit())

show("async unknown", lambda: m.set_async_exc(_thread.get_ident() + 1, ValueError))


def async_self():
    try:
        m.set_async_exc(_thread.get_ident(), ValueError)
        for _ in range(100000):
            pass
        return "not raised"
    except ValueError as error:
        return "raised " + repr(str(error))


print("async self", async_self())

# ---- pending calls
ran = []
print("pending", m.add_pending(lambda: ran.append("ran")), m.make_pending(), ran)

# ---- the current frame
module_facts = m.frame_facts()
print("module frame", module_facts[0] is globals(), module_facts[1] is globals(),
      module_facts[2] is builtins.__dict__, module_facts[3], module_facts[5])


def inner(a, b=2):
    c = a + b
    facts = m.frame_facts()
    print("function frame", facts[0] is globals(), sorted(facts[1].items()), facts[3])
    show("frame var a", lambda: m.frame_var("a"))
    return c


inner(1)


def outer():
    x = 41
    print("frame var", m.frame_var("x"))
    show("frame var missing", lambda: m.frame_var("nope"))


outer()

print("func name", m.func_name(inner), m.func_name(len), m.func_name([].append),
      m.func_name(3), m.func_name(int))

# ---- evaluation and compilation
code = compile("x = 1\ny", "s", "exec")
g = {"y": 2}
show("eval exec", lambda: m.eval_code(code, g, N))
print("globals after", sorted(g))
g = {"y": 2}
l = {"y": 3}
show("eval locals", lambda: m.eval_code(code, g, l))
print("locals after", sorted(g), sorted(l))
show("eval expr", lambda: m.eval_code(compile("y + 1", "s", "eval"), {"y": 5}, N))
show("eval bad globals", lambda: m.eval_code(code, 1, N))
show("eval no builtins", lambda: m.eval_code(compile("len", "s", "eval"),
                                             {"__builtins__": {}}, N))

for start in (256, 257, 258, 0, 999):
    result = None
    try:
        result = m.compile_string(b"1+1\n", "f.py", start)
        print("compile", start, type(result).__name__, result.co_filename)
    except Exception as error:
        print("compile", start, type(error).__name__, error)
show("compile syntax", lambda: m.compile_string(b"1+\n", "f.py", 257))

d = {}
show("run exec", lambda: m.run_string(b"a = 1\nb = a + 1\n", 257, d, N))
print("run namespace", sorted(d), d["__builtins__"] is builtins.__dict__)
show("run eval", lambda: m.run_string(b"b * 3", 258, d, d))
show("run error", lambda: m.run_string(b"zz", 258, {}, N))
sys.stdout.flush()
print("simple", m.run_simple(b"print('hi', __name__)"))
sys.stdout.flush()
print("simple error", m.run_simple(b"1/0"))

# ---- code and frame objects
empty = m.code_new_empty("f.pyx", "fn", 12)
print("empty", empty.co_name, empty.co_qualname, empty.co_filename, empty.co_firstlineno,
      empty.co_varnames, empty.co_argcount)
print("empty fields", m.code_fields(empty))
print("addr2line", [m.addr2line(empty, addr) for addr in (-1, 0, 1000)])

g = {"G": 1}
frame_facts = m.frame_new(empty, g, N)
frame = frame_facts[0]
print("frame new", frame_facts[1:], frame.f_lineno, frame.f_back, frame.f_globals is g,
      frame.f_builtins is builtins.__dict__, frame.f_code is empty)

BYTES = b"\x00\x00"
args = ("a", "b", "c", "d", "e", "f")
made = m.code_new(2, 1, 1, 6, 4, 0x3 | 0x4 | 0x8, BYTES, (None,), (), args, (), (),
                  "made.py", "maker", "Q.maker", 7, b"", b"")
print("made", made.co_name, made.co_qualname, made.co_filename, made.co_firstlineno,
      made.co_argcount, made.co_posonlyargcount, made.co_kwonlyargcount, made.co_varnames,
      made.co_flags & 0xF)
print("made fields", m.code_fields(made))


def code_new(**changes):
    values = dict(argcount=1, posonly=0, kwonly=0, nlocals=1, stacksize=1, flags=3,
                  code=BYTES, consts=(), names=(), varnames=("a",), freevars=(),
                  cellvars=(), filename="x.py", name="f", qualname="f", line=1,
                  linetable=b"", exceptiontable=b"")
    values.update(changes)
    return m.code_new(*values.values())


show("too small", lambda: code_new(argcount=2))
show("posonly > argcount", lambda: code_new(posonly=2))
show("negative stack", lambda: code_new(stacksize=-1))
show("code not bytes", lambda: code_new(code="xx"))
show("odd code", lambda: code_new(code=b"\x00"))
show("non-str varname", lambda: code_new(varnames=(1,)))
show("nlocals mismatch", lambda: code_new(nlocals=2))
show("name not str", lambda: code_new(name=None))
show("qualname NULL", lambda: code_new(qualname=N))
show("stacksize 0", lambda: code_new(stacksize=0).co_stacksize)
cells = code_new(freevars=("x",), cellvars=("a",))
print("cells", cells.co_freevars, cells.co_cellvars, cells.co_varnames)

# ---- context variables
print("types", m.context_types() == (contextvars.Context, contextvars.ContextVar,
                                     contextvars.Token))
var = m.ctxvar_new("v", N)
print("var", var.name, type(var).__name__)
print("get missing", m.ctxvar_get(var, N))
print("get default", m.ctxvar_get(var, "dflt"))
with_default = m.ctxvar_new("w", 5)
print("get var default", m.ctxvar_get(with_default, N))
token = m.ctxvar_set(var, 10)
print("token", type(token).__name__, m.ctxvar_get(var, N), var.get())
print("reset", m.ctxvar_reset(var, token), m.ctxvar_get(var, N))
show("set bad var", lambda: m.ctxvar_set(1, 2))
show("reset bad token", lambda: m.ctxvar_reset(var, 2))
show("get bad var", lambda: m.ctxvar_get(1, N))
show("copy bad", lambda: m.context_copy(1))
show("enter bad", lambda: m.context_enter(1))

ctx = m.context_new()
print("new", type(ctx).__name__, len(ctx))
current = m.context_copy_current()
print("copy current", type(current).__name__, var in current)
show("exit not entered", lambda: "x" if m.context_exit(ctx) else "y")
print("enter", m.context_enter(ctx))
var.set(99)
print("inside", var.get(), ctx[var])
show("enter twice", lambda: m.context_enter(ctx))
other = m.context_new()
print("enter other", m.context_enter(other))
show("exit wrong", lambda: m.context_exit(ctx))
print("exit other", m.context_exit(other))
print("exit", m.context_exit(ctx))
print("outside", var.get("unset"), m.context_copy(ctx)[var])

# ---- PyOS and hashing


class PathLike:
    def __init__(self, value):
        self.value = value

    def __fspath__(self):
        return self.value


for value in ("a", b"b", PathLike("p"), PathLike(3), 1):
    show("fspath " + type(value).__name__, lambda: m.fspath(value))
print("hash buffer", m.hash_buffer(b"abc") == hash(b"abc"), m.hash_buffer(b""))
print("strings", m.runtime_strings())
