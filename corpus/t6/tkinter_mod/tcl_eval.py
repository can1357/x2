# tier: 6
# features: tkinter, _tkinter, capi, tcl-oracle-major
# expect: stdout
# tkinter.Tcl() without Tk: evaluation, Python<->Tcl value conversion, commands, errors, traces.
import tkinter

t = tkinter.Tcl()
print(t.eval('expr {2**70}'), t.tk.getint(t.eval('expr {-2**70}')))
print(repr(t.eval('list a {b c} d')), t.tk.splitlist('a {b c} d'))
print(t.tk.call('list', 1, 2.5, 'x y', (1, (2, 3)), True, -2**80, 2**46, b'raw'))
print(t.tk.call('expr', '1+2'), type(t.tk.call('expr', '1.5*2')).__name__)
print(t.tk.call('string', 'length', 'h\u00e9\U0001f600'), t.eval('string toupper h\u00e9'))
print(repr(t.tk.call('binary', 'format', 'a3', b'ab\x00')), t.tk.call('lindex', [1, [2, 3]], 1))
print(t.tk.getboolean('yes'), t.tk.getdouble('1.5'), t.tk.getint('0x10'))
for bad in ('getint', 'getdouble', 'getboolean'):
    try:
        getattr(t.tk, bad)('nope')
    except tkinter.TclError as e:
        print(bad, 'TclError', e)

def cb(*args):
    return 'ret:' + '|'.join(args)
t.createcommand('pycb', cb)
print(t.eval('pycb 1 {2 3}'), t.tk.call('pycb', 'a', 7))
t.createcommand('pyint', lambda: 42)
print(repr(t.eval('pyint')), t.eval('expr {[pyint] + 1}'))

def boom():
    raise ValueError('boom')
t.createcommand('boom', boom)
try:
    t.eval('boom')
except tkinter.TclError as e:
    print('TclError', repr(e))
print(t.eval('catch boom msg; set msg'))
try:
    t.eval('error {tcl err}')
except tkinter.TclError as e:
    print('TclError', e)
t.tk.deletecommand('pycb')
try:
    t.eval('pycb')
except tkinter.TclError as e:
    print('TclError', e)

v = tkinter.StringVar(t, 'init', 'myvar')
log = []
name = v.trace_add('write', lambda *a: log.append((a[0], a[2], v.get())))
t.eval('set myvar hello')
v.set('again')
v.trace_remove('write', name)
v.set('quiet')
print(log, t.getvar('myvar'), v.trace_info())
iv = tkinter.IntVar(t, 5)
bv = tkinter.BooleanVar(t, True)
dv = tkinter.DoubleVar(t, 0.25)
print(iv.get(), bv.get(), dv.get())
t.setvar('arr(x)', 'ax')
print(t.eval('array names arr'), t.getvar('arr(x)'), t.eval('info exists nosuch'))
