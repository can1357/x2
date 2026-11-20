//! _contextvars expectations recorded with CPython 3.14.6.
//!
//! Designed run counts: 12 interpreters total, 11 without stress (7 behavioral
//! programs and one 4-mode smoke matrix), plus one focused Match-driver stress
//! program. The stress case imports only `_contextvars`: 8 variables, 16 sets,
//! 8 resets, 2 copies and 2 snapshot iterators; stdlib imports run without stress.

mod support;

use abi::Value;
use objects::dict::{self, Dict};
use objects::{Gc, intern};
use vm::{VmThread, call, function};

fn interpreter(config: vm::VmConfig) -> Box<vm::Interpreter> {
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    interp
}

fn run(vm: &mut VmThread, source: &str) -> Value {
    let unit = support::compile(vm, source, "<contextvars test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::exact(globals).expect("namespace");
    let name = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let value = intern::intern_static(&mut vm.rt, "__main__").expect("name");
    dict::setitem(&mut vm.rt, namespace, name, value).expect("module name");
    let function = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    globals
}

#[test]
fn small_context_switch_smoke_across_driver_modes() {
    for (driver, reenter) in support::MODES {
        let mut interp = interpreter(support::config(driver, reenter, false));
        let vm = interp.main_context_mut();
        run(
            vm,
            r"
from _contextvars import ContextVar, Token, copy_context
v = ContextVar('smoke', default=0)
token = v.set(1)
assert token.old_value is Token.MISSING
snapshot = copy_context()
with v.set(2):
    assert v.get() == 2
    assert snapshot.run(lambda: v.get()) == 1
v.reset(token)
assert v.get() == 0
assert snapshot[v] == 1
",
        );
    }
}

#[test]
fn focused_gc_stress_preserves_shared_nodes_tokens_and_iterator_snapshots() {
    let mut interp = interpreter(support::config(vm::Driver::Match, false, true));
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
from _contextvars import ContextVar, copy_context
variables = [ContextVar(str(i)) for i in range(8)]
tokens = [var.set([i]) for i, var in enumerate(variables)]
saved = copy_context()
snapshot = saved.copy()
keys = saved.keys()
items = saved.items()
for i, var in enumerate(variables):
    saved.run(var.set, [i + 8])
for var, token in zip(variables, tokens):
    var.reset(token)
assert all(var.get(None) is None for var in variables)
assert set(keys) == set(variables)
assert sorted(value[0] for var, value in items) == list(range(8))
assert [snapshot[var][0] for var in variables] == list(range(8))
assert [saved[var][0] for var in variables] == list(range(8, 16))
",
    );
}

#[test]
fn variables_defaults_hashes_tokens_and_context_managers() {
    let mut interp = interpreter(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
from _contextvars import Context, ContextVar, Token, copy_context
v = ContextVar('value')
assert v.name == 'value'
assert v.get(None) is None
try:
    v.get()
except LookupError as error:
    assert error.args == (v,)
else:
    raise AssertionError('get without default must fail')
default = []
w = ContextVar('default', default=default)
assert w.get() is default
assert w.get(None) is None
assert w not in copy_context()
assert copy_context().get(w) is None
assert repr(v) == "<ContextVar name='value' at " + hex(id(v)) + '>'
assert repr(w) == "<ContextVar name='default' default=[] at " + hex(id(w)) + '>'
expected_hash = object.__hash__(v) ^ hash(v.name)
if expected_hash == -1:
    expected_hash = -2
assert hash(v) == expected_hash
first = v.set(1)
assert first.var is v
assert first.old_value is Token.MISSING
assert repr(Token.MISSING) == '<Token.MISSING>'
assert type(Token.MISSING).__module__ == 'Token'
assert type(Token.MISSING).__name__ == 'MISSING'
assert repr(first) == '<Token var=' + repr(v) + ' at ' + hex(id(first)) + '>'
second = v.set(2)
assert second.old_value == 1
assert v.get() == 2
v.reset(first)
assert v.get('absent') == 'absent'
v.reset(second)
assert v.get() == 1
assert first.old_value is Token.MISSING
assert second.old_value == 1
assert repr(first) == '<Token used var=' + repr(v) + ' at ' + hex(id(first)) + '>'
with v.set(3) as token:
    assert token.var is v
    assert token.old_value == 1
    assert v.get() == 3
    assert token.__enter__() is token
assert v.get() == 1
assert token.__enter__() is token
try:
    with v.set(4):
        raise ValueError('body')
except ValueError as error:
    assert str(error) == 'body'
assert v.get() == 1
for item in [first, copy_context()]:
    try:
        hash(item)
    except TypeError as error:
        assert str(error) == "unhashable type: '" + type(item).__module__ + '.' + type(item).__name__ + "'"
    else:
        raise AssertionError('unhashable context/token')
assert ContextVar[int].__origin__ is ContextVar
assert ContextVar[int].__args__ == (int,)
assert Token[str].__origin__ is Token
"#,
    );
}

#[test]
fn context_switches_restore_on_errors_and_reentrancy() {
    let mut interp = interpreter(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
from _contextvars import Context, ContextVar, copy_context
v = ContextVar('x', default=0)
v.set(1)
outer = copy_context()
empty = Context()
assert len(empty) == 0
assert repr(empty) == '<_contextvars.Context object at ' + hex(id(empty)) + '>'
assert empty.run(v.get) == 0
assert v.get() == 1
token = empty.run(v.set, 2)
assert empty[v] == 2
assert outer[v] == 1
assert empty.run(lambda **kw: kw, func=8) == {'func': 8}
assert empty.run(lambda a, *, b: a + b, 3, b=4) == 7
inside = empty.run(copy_context)
assert inside == empty
assert inside is not empty
def fail():
    v.set(9)
    raise ValueError('failure')
try:
    empty.run(fail)
except ValueError as error:
    assert str(error) == 'failure'
assert empty[v] == 9
assert v.get() == 1
try:
    empty.run(empty.run, v.get)
except RuntimeError as error:
    assert str(error) == 'cannot enter context: ' + repr(empty) + ' is already entered'
else:
    raise AssertionError('re-entry must fail')
assert empty.run(v.get) == 9
try:
    empty.run(1)
except TypeError as error:
    assert str(error) == "'int' object is not callable"
assert empty.run(v.get) == 9
empty.run(v.reset, token)
assert len(empty) == 0
assert v.get() == 1
# Context copies never copy their entered flag.
assert empty.run(empty.copy).run(v.get) == 0
"#,
    );
}

#[test]
fn persistent_updates_snapshot_iterators_and_mapping_equality() {
    let mut interp = interpreter(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
from _contextvars import Context, ContextVar, copy_context
variables = [ContextVar('v' + str(i)) for i in range(128)]
tokens = [v.set(i) for i, v in enumerate(variables)]
original = copy_context()
copy = original.copy()
keys = original.keys()
values = original.values()
items = original.items()
assert iter(keys) is keys
assert iter(values) is values
assert iter(items) is items
assert type(keys).__name__ == 'keys'
assert type(values).__name__ == 'values'
assert type(items).__name__ == 'items'
assert len(keys) == len(values) == len(items) == 128
for i, v in enumerate(variables):
    original.run(v.set, i + 1000)
assert [copy[v] for v in variables] == list(range(128))
assert [original[v] for v in variables] == list(range(1000, 1128))
assert original != copy
assert copy == copy.copy()
assert Context() == Context()
assert Context() != {}
assert set(keys) == set(variables)
assert sorted(values) == list(range(128))
assert {v: i for v, i in items} == {v: i for i, v in enumerate(variables)}
assert len(keys) == len(values) == len(items) == 128
assert list(keys) == list(values) == list(items) == []
assert set(iter(copy)) == set(variables)
def hamt_order(var):
    h = hash(var)
    folded = ((h & 0xffffffff) ^ (h >> 32)) & 0xffffffff
    if folded == 0xffffffff:
        folded = 0xfffffffe
    return tuple((folded >> shift) & 31 for shift in range(0, 35, 5))
assert list(copy.keys()) == sorted(variables, key=hamt_order)
assert len(copy) == 128
assert all(v in copy for v in variables)
assert copy.get(variables[4]) == 4
assert copy.get(ContextVar('absent')) is None
assert copy.get(ContextVar('default', default=42), 'fallback') == 'fallback'
try:
    copy[ContextVar('absent')]
except KeyError as error:
    assert type(error.args[0]) is ContextVar
else:
    raise AssertionError('missing mapping key')
for v, token in zip(variables, tokens):
    v.reset(token)
assert len(copy_context()) == 0
assert len(copy) == len(original) == 128
# Both snapshots must survive reentrant mutation during a value comparison.
key = ContextVar('equal')
left = Context()
right = Context()
class Equal:
    def __eq__(self, other):
        left.run(key.set, 'changed-left')
        right.run(key.set, 'changed-right')
        return True
left.run(key.set, Equal())
right.run(key.set, object())
assert left == right
assert left[key] == 'changed-left'
assert right[key] == 'changed-right'
",
    );
}

#[test]
fn token_validation_order_and_non_lifo_missing_reset() {
    let mut interp = interpreter(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
from _contextvars import Context, ContextVar, Token
v = ContextVar('x')
w = ContextVar('x')
token = v.set(1)
try:
    w.reset(token)
except ValueError as error:
    assert str(error) == repr(token) + ' was created by a different ContextVar'
try:
    Context().run(v.reset, token)
except ValueError as error:
    assert str(error) == repr(token) + ' was created in a different Context'
assert v.get() == 1
v.reset(token)
for reset in [lambda: v.reset(token), lambda: w.reset(token), lambda: Context().run(v.reset, token), lambda: token.__exit__(None, None, None)]:
    try:
        reset()
    except RuntimeError as error:
        assert str(error) == repr(token) + ' has already been used once'
    else:
        raise AssertionError('used token accepted')
for invalid in [None, 1, 'bad']:
    try:
        v.reset(invalid)
    except TypeError as error:
        assert str(error) == 'expected an instance of Token, got ' + repr(invalid)
    else:
        raise AssertionError('invalid token accepted')
# Non-LIFO resets can remove the current value and subsequently restore an
# older token's value, without requiring stack-like reset order.
a = v.set(1)
v.reset(a)
b = v.set(2)
c = v.set(3)
v.reset(b)
v.reset(c)
assert v.get() == 2
",
    );
}

#[test]
fn argument_errors_immutability_and_module_reimport() {
    let mut interp = interpreter(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import _contextvars as module
from _contextvars import Context, ContextVar, Token, copy_context
assert sorted(vars(module)) == ['Context', 'ContextVar', 'Token', '__doc__', '__loader__', '__name__', '__package__', '__spec__', 'copy_context']
assert module.__doc__ == 'Context Variables'
def error(f):
    try:
        f()
    except Exception as exc:
        return type(exc).__name__, str(exc)
    raise AssertionError('expected failure')
assert error(lambda: ContextVar()) == ('TypeError', 'ContextVar() takes exactly 1 positional argument (0 given)')
assert error(lambda: ContextVar(name='x')) == ('TypeError', 'ContextVar() takes exactly 1 positional argument (0 given)')
assert error(lambda: ContextVar('x', 1)) == ('TypeError', 'ContextVar() takes at most 1 positional argument (2 given)')
assert error(lambda: ContextVar('x', default=1, extra=2)) == ('TypeError', 'ContextVar() takes at most 2 arguments (3 given)')
assert error(lambda: ContextVar('x', bad=1)) == ('TypeError', "ContextVar() got an unexpected keyword argument 'bad'")
assert error(lambda: ContextVar('x', defaut=1)) == ('TypeError', "ContextVar() got an unexpected keyword argument 'defaut'. Did you mean 'default'?")
assert error(lambda: ContextVar(1)) == ('TypeError', 'context variable name must be a str')
assert error(lambda: Context(1)) == ('TypeError', 'Context() does not accept any arguments')
assert error(lambda: Context(x=1)) == ('TypeError', 'Context() does not accept any arguments')
assert error(lambda: Token()) == ('RuntimeError', 'Tokens can only be created by ContextVars')
assert error(lambda: Token(1, x=1)) == ('RuntimeError', 'Tokens can only be created by ContextVars')
assert error(lambda: type(Token.MISSING)()) == ('TypeError', "cannot create 'Token.MISSING' instances")
assert error(lambda: copy_context(1)) == ('TypeError', '_contextvars.copy_context() takes no arguments (1 given)')
assert error(lambda: copy_context(x=1)) == ('TypeError', '_contextvars.copy_context() takes no keyword arguments')
v = ContextVar('x')
assert error(lambda: v.get(default=1)) == ('TypeError', 'ContextVar.get() takes no keyword arguments')
assert error(lambda: v.get(1, 2)) == ('TypeError', 'get expected at most 1 argument, got 2')
assert error(lambda: v.set()) == ('TypeError', 'ContextVar.set() takes exactly one argument (0 given)')
assert error(lambda: v.set(value=1)) == ('TypeError', 'ContextVar.set() takes no keyword arguments')
assert error(lambda: v.reset()) == ('TypeError', 'ContextVar.reset() takes exactly one argument (0 given)')
assert error(lambda: Context().run()) == ('TypeError', 'run() missing 1 required positional argument')
assert error(lambda: Context().run(func=lambda: 1)) == ('TypeError', 'run() missing 1 required positional argument')
assert error(lambda: Context().get()) == ('TypeError', 'get expected at least 1 argument, got 0')
assert error(lambda: Context().get(1)) == ('TypeError', 'a ContextVar key was expected, got 1')
assert error(lambda: Context()[1]) == ('TypeError', 'a ContextVar key was expected, got 1')
assert error(lambda: 1 in Context()) == ('TypeError', 'a ContextVar key was expected, got 1')
assert error(lambda: setattr(v, 'name', 'new')) == ('AttributeError', 'readonly attribute')
token = v.set(5)
assert error(lambda: setattr(token, 'var', None)) == ('AttributeError', "attribute 'var' of '_contextvars.Token' objects is not writable")
assert error(lambda: type('Subclass', (Context,), {})) == ('TypeError', "type '_contextvars.Context' is not an acceptable base type")
assert error(lambda: type('Subclass', (ContextVar,), {})) == ('TypeError', "type '_contextvars.ContextVar' is not an acceptable base type")
assert error(lambda: type('Subclass', (Token,), {})) == ('TypeError', "type '_contextvars.Token' is not an acceptable base type")
import sys
del sys.modules['_contextvars']
import _contextvars as again
assert again.ContextVar is ContextVar
assert again.Context is Context
assert again.Token is Token
assert again.Token.MISSING is Token.MISSING
assert v.get() == 5
v.reset(token)
"#,
    );
}

#[test]
fn contextvar_str_subclasses_hash_once_and_preserve_name_identity() {
    let mut interp = interpreter(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
from _contextvars import ContextVar
calls = []
class Name(str):
    def __hash__(self):
        calls.append('hash')
        return 123
name = Name('subclass')
v = ContextVar(name)
assert v.name is name
assert calls == ['hash']
hash(v)
v.set(1)
assert v.get() == 1
assert calls == ['hash']
class Unhashable(str):
    __hash__ = None
try:
    ContextVar(Unhashable('x'))
except TypeError as error:
    assert str(error) == "unhashable type: 'Unhashable'"
else:
    raise AssertionError('name hash failure must propagate')
"#,
    );
}

#[test]
fn pure_python_contextvars_facade_uses_native_types() {
    // Requires the native _abc dependency of _collections_abc, not decimal/asyncio.
    let mut interp = interpreter(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import contextvars
import _contextvars
assert contextvars.ContextVar is _contextvars.ContextVar
assert contextvars.Context is _contextvars.Context
assert contextvars.Token is _contextvars.Token
assert contextvars.copy_context is _contextvars.copy_context
from _collections_abc import Mapping
assert isinstance(contextvars.Context(), Mapping)
# This import also requires the native _thread.RLock dependency. Its actual
# ContextVar is initialized by the unchanged reference stdlib source.
import _py_warnings
warnings_context = _py_warnings._warnings_context
try:
    warnings_context.get()
except LookupError:
    pass
else:
    raise AssertionError('initial warning context')
old = []
warnings_context.set(old)
saved = warnings_context.get()
warnings_context.set(['temporary'])
warnings_context.set(saved)
assert warnings_context.get() is old
",
    );
}
