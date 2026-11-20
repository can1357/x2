//! Native `_sqlite3` (system libsqlite3, ADR 0077) against CPython 3.15.2: module surface,
//! exception hierarchy and messages, parameter binding, rows, user functions, aggregates,
//! window functions, collations, the authorizer/progress/trace callbacks, unraisable callback
//! errors, BLOB I/O, adapters and converters, transactions and `autocommit`, backup,
//! serialization, `iterdump`, limits and configuration. Every assertion holds on the oracle.
//!
//! Budget: one Match-driver interpreter, no GC stress; in-memory databases only.

mod support;

use objects::{Gc, dict, intern};
use vm::{Driver, call, function};

const PROGRAM: &str = r#"import _sqlite3, sqlite3, datetime, io, sys
def raises(f, kind, message):
    try:
        f()
    except kind as error:
        assert type(error) is kind and str(error) == message, (type(error), str(error), message)
        return error
    else:
        raise AssertionError('no ' + kind.__name__ + ': ' + message)
names = sorted(n for n in vars(_sqlite3) if not n.startswith(('__', 'SQLITE_')))
assert names == ['Blob', 'Connection', 'Cursor', 'DataError', 'DatabaseError', 'Error', 'IntegrityError', 'InterfaceError', 'InternalError', 'LEGACY_TRANSACTION_CONTROL', 'NotSupportedError', 'OperationalError', 'PARSE_COLNAMES', 'PARSE_DECLTYPES', 'PrepareProtocol', 'ProgrammingError', 'Row', 'Warning', 'adapt', 'adapters', 'complete_statement', 'connect', 'converters', 'enable_callback_tracebacks', 'register_adapter', 'register_converter', 'sqlite_version', 'threadsafety'], names
assert len([n for n in vars(_sqlite3) if n.startswith('SQLITE_')]) >= 160
assert _sqlite3.SQLITE_CONSTRAINT_UNIQUE == 2067 and _sqlite3.SQLITE_DENY == 1 and _sqlite3.SQLITE_LIMIT_WORKER_THREADS == 11
assert 'SELECT' in _sqlite3.SQLITE_KEYWORDS and _sqlite3.LEGACY_TRANSACTION_CONTROL == -1
assert [c.__name__ for c in sqlite3.ProgrammingError.__mro__] == ['ProgrammingError', 'DatabaseError', 'Error', 'Exception', 'BaseException', 'object']
assert sqlite3.Warning.__bases__ == (Exception,) and sqlite3.Error.__module__ == 'sqlite3'
assert sqlite3.Connection.__module__ == 'sqlite3' and sqlite3.Row.__qualname__ == 'Row'
assert sqlite3.complete_statement('select 1;') and not sqlite3.complete_statement('select 1')
cx = sqlite3.connect(':memory:')
assert cx.isolation_level == '' and cx.autocommit == -1 and not cx.in_transaction
assert cx.Error is sqlite3.Error and cx.text_factory is str and cx.row_factory is None
cu = cx.execute('create table t(i integer primary key, s text, f real, b blob, d date)')
assert cu.rowcount == -1 and cu.description is None and cu.lastrowid == 0
cu.executemany('insert into t(s, f, b) values (?, ?, ?)', [('a', 1.5, b'x'), ('b', None, bytearray(b'yz')), ('\u20ac', -2.0, memoryview(b''))])
assert cu.rowcount == 3 and cx.in_transaction and cx.total_changes == 3
cx.commit()
assert not cx.in_transaction
rows = cx.execute('select i, s, f, b from t order by i').fetchall()
assert rows == [(1, 'a', 1.5, b'x'), (2, 'b', None, b'yz'), (3, '\u20ac', -2.0, b'')], rows
cu = cx.execute('select s as "name [x]", i from t where i > :lo', {'lo': 1})
assert [d[0] for d in cu.description] == ['name [x]', 'i'] and cu.description[0][1:] == (None,) * 6
assert cu.fetchone() == ('b', 2) and cu.fetchmany(5) == [('\u20ac', 3)] and cu.fetchone() is None
assert cx.execute('select ?', (2**63 - 1,)).fetchone()[0] == 2**63 - 1
raises(lambda: cx.execute('select ?', (2**63,)), OverflowError, 'Python int too large to convert to SQLite INTEGER')
raises(lambda: cx.execute('select ?', (object(),)), sqlite3.ProgrammingError, "Error binding parameter 1: type 'object' is not supported")
raises(lambda: cx.execute('select ?, ?', (1,)), sqlite3.ProgrammingError, 'Incorrect number of bindings supplied. The current statement uses 2, and there are 1 supplied.')
raises(lambda: cx.execute('select :a', {}), sqlite3.ProgrammingError, 'You did not supply a value for binding parameter :a.')
raises(lambda: cx.execute('select ?', {'a': 1}), sqlite3.ProgrammingError, 'Binding 1 has no name, but you supplied a dictionary (which has only names).')
raises(lambda: cx.execute('select :a', (1,)), sqlite3.ProgrammingError, "Binding 1 (':a') is a named parameter, but you supplied a sequence which requires nameless (qmark) placeholders.")
raises(lambda: cx.execute('select 1; select 2'), sqlite3.ProgrammingError, 'You can only execute one statement at a time.')
raises(lambda: cx.execute('select \0'), sqlite3.ProgrammingError, 'the query contains a null character')
raises(lambda: cx.executemany('select ?', [(1,)]), sqlite3.ProgrammingError, 'executemany() can only execute DML statements.')
e = raises(lambda: cx.execute('selec 1'), sqlite3.OperationalError, 'near "selec": syntax error')
assert e.sqlite_errorcode == 1 and e.sqlite_errorname == 'SQLITE_ERROR'
cx.execute('create table u(x unique)')
cx.execute('insert into u values (1)')
e = raises(lambda: cx.execute('insert into u values (1)'), sqlite3.IntegrityError, 'UNIQUE constraint failed: u.x')
assert e.sqlite_errorcode == 2067 and e.sqlite_errorname == 'SQLITE_CONSTRAINT_UNIQUE'
raises(lambda: cx.execute(1), TypeError, 'execute() argument 1 must be str, not int')
raises(lambda: sqlite3.Cursor(1), TypeError, 'Cursor() argument 1 must be sqlite3.Connection, not int')
raises(lambda: sqlite3.Row(1, ()), TypeError, 'Row() argument 1 must be sqlite3.Cursor, not int')
raises(lambda: sqlite3.connect(':memory:', isolation_level='x'), ValueError, "isolation_level string must be '', 'DEFERRED', 'IMMEDIATE', or 'EXCLUSIVE'")
raises(lambda: sqlite3.connect(':memory:', autocommit=2), ValueError, 'autocommit must be True, False, or sqlite3.LEGACY_TRANSACTION_CONTROL')
# Row
cx.row_factory = sqlite3.Row
r = cx.execute('select 1 as Alpha, 2 as beta').fetchone()
assert type(r) is sqlite3.Row and r.keys() == ['Alpha', 'beta'] and r['ALPHA'] == 1 and r[-1] == 2 and r[0:1] == (1,)
assert list(r) == [1, 2] and len(r) == 2 and r == cx.execute('select 1 as Alpha, 2 as beta').fetchone()
raises(lambda: r['gamma'], IndexError, 'No item with that key')
raises(lambda: r[1.0], IndexError, 'Index must be int or string')
cx.row_factory = None
# functions, aggregates, window functions, collations
cx.create_function('twice', 1, lambda x: x * 2, deterministic=True)
assert cx.execute("select twice(21), twice('ab'), twice(?)", (b'x',)).fetchone() == (42, 'abab', b'xx')
import gc
visited = []
def collecting(x):
    gc.collect()
    visited.append(x)
    return str(x)
cx.create_function('collecting', 1, collecting)
rows = cx.execute('select collecting(1) union all select collecting(2)')
assert visited == [1]
assert rows.fetchone() == ('1',) and visited == [1, 2]
assert rows.fetchone() == ('2',) and rows.fetchone() is None
cx.create_function('boom', 0, lambda: 1 / 0)
raises(lambda: cx.execute('select boom()'), sqlite3.OperationalError, 'user-defined function raised exception')
raises(lambda: cx.create_function('f', 1000, len), sqlite3.ProgrammingError, "'narg' must be between -1 and 127, not 1000") if sqlite3.connect(':memory:').getlimit(sqlite3.SQLITE_LIMIT_FUNCTION_ARG) == 127 else None
class Sum:
    def __init__(self): self.total = 0
    def step(self, value): self.total += value
    def value(self): return self.total
    def inverse(self, value): self.total -= value
    def finalize(self): return self.total
cx.create_aggregate('mysum', 1, Sum)
assert cx.execute('select mysum(i) from t').fetchone() == (6,)
cx.create_window_function('wsum', 1, Sum)
assert cx.execute('select wsum(i) over (order by i rows between 1 preceding and current row) from t').fetchall() == [(1,), (3,), (5,)]
cx.create_collation('rev', lambda a, b: (a < b) - (a > b))
assert [r[0] for r in cx.execute('select s from t order by s collate rev')] == ['\u20ac', 'b', 'a']
raises(lambda: cx.create_collation('x', 1), TypeError, 'parameter must be callable')
# authorizer, progress handler, trace callback
cx.set_authorizer(lambda action, *args: sqlite3.SQLITE_DENY if args[1] == 's' else sqlite3.SQLITE_OK)
raises(lambda: cx.execute('select s from t'), sqlite3.DatabaseError, 'access to t.s is prohibited')
cx.set_authorizer(None)
cx.set_progress_handler(lambda: 1, 1)
raises(lambda: cx.execute('select count(*) from t'), sqlite3.OperationalError, 'interrupted')
cx.set_progress_handler(None, 1)
traced = []
cx.set_trace_callback(traced.append)
cx.execute('select ?', ('q',))
cx.set_trace_callback(None)
assert traced == ["select 'q'"], traced
# unraisable callback errors
caught = []
sys.unraisablehook = caught.append
sqlite3.enable_callback_tracebacks(True)
cx.set_trace_callback(lambda statement: 1 / 0)
cx.execute('select 1')
cx.set_trace_callback(None)
sqlite3.enable_callback_tracebacks(False)
assert len(caught) == 1 and type(caught[0].exc_value) is ZeroDivisionError and caught[0].err_msg.startswith('Exception ignored on sqlite3 callback <function'), caught
# blobs
cx.execute("insert into t(b) values (zeroblob(8))")
with cx.blobopen('t', 'b', 4) as blob:
    assert len(blob) == 8 and blob.read(2) == b'\0\0' and blob.tell() == 2
    blob.write(b'ab')
    blob.seek(-1, 2)
    blob[0] = 65
    blob[5:7] = b'xy'
    assert blob[:] == b'A\0ab\0xy\0' and blob[0] == 65 and blob[::3] == b'Aby'
    raises(lambda: blob.write(b'123456789'), ValueError, 'data longer than blob length')
    raises(lambda: blob[8], IndexError, 'Blob index out of range')
raises(lambda: blob.read(), sqlite3.ProgrammingError, 'Cannot operate on a closed blob.')
# adapters and converters
sqlite3.register_converter('point', lambda b: tuple(map(float, b.split(b';'))))
class Point:
    def __init__(self, x, y): self.x, self.y = x, y
    def __conform__(self, protocol):
        if protocol is sqlite3.PrepareProtocol: return f'{self.x};{self.y}'
dx = sqlite3.connect(':memory:', detect_types=sqlite3.PARSE_DECLTYPES | sqlite3.PARSE_COLNAMES)
dx.execute('create table p(v point)')
dx.execute('insert into p values (?)', (Point(1, 2),))
assert dx.execute('select v from p').fetchone() == ((1.0, 2.0),)
assert dx.execute('select v as "v [point]", v as plain from p').fetchone()[0] == (1.0, 2.0)
assert sqlite3.adapt(Point(3, 4)) == '3;4' and sqlite3.adapt(1.5, sqlite3.PrepareProtocol, 'alt') == 'alt'
raises(lambda: sqlite3.adapt(object()), sqlite3.ProgrammingError, "can't adapt")
dx.close()
raises(lambda: dx.execute('select 1'), sqlite3.ProgrammingError, 'Cannot operate on a closed database.')
# transactions and autocommit
ax = sqlite3.connect(':memory:', autocommit=False)
assert ax.in_transaction and ax.autocommit is False
ax.execute('create table z(a)')
ax.rollback()
assert ax.in_transaction and ax.execute("select count(*) from sqlite_master").fetchone() == (0,)
ax.autocommit = True
assert not ax.in_transaction
ax.close()
with sqlite3.connect(':memory:') as wx:
    wx.execute('create table w(a)')
    wx.execute('insert into w values (1)')
assert not wx.in_transaction
# backup, serialize, iterdump, limits, config
target = sqlite3.connect(':memory:')
progress = []
cx.commit()
cx.backup(target, pages=1, progress=lambda *a: progress.append(a))
assert target.execute('select count(*) from t').fetchone() == (4,) and progress[-1][1] == 0
data = cx.serialize()
copy = sqlite3.connect(':memory:')
copy.deserialize(data)
assert copy.execute('select count(*) from t').fetchone() == (4,)
dump = list(copy.iterdump())
assert dump[0] == 'BEGIN TRANSACTION;' and dump[-1] == 'COMMIT;' and any(line.startswith('CREATE TABLE t(') for line in dump)
assert cx.setlimit(sqlite3.SQLITE_LIMIT_SQL_LENGTH, 100) > 100 and cx.getlimit(sqlite3.SQLITE_LIMIT_SQL_LENGTH) == 100
raises(lambda: cx.execute('select 1 ' + ' ' * 100), sqlite3.DataError, 'query string is too large')
cx.setlimit(sqlite3.SQLITE_LIMIT_SQL_LENGTH, 1000000)
raises(lambda: cx.getlimit(1000), sqlite3.ProgrammingError, "'category' is out of bounds")
assert cx.getconfig(sqlite3.SQLITE_DBCONFIG_ENABLE_FKEY) in (False, True)
cx.setconfig(sqlite3.SQLITE_DBCONFIG_ENABLE_FKEY, True)
assert cx.getconfig(sqlite3.SQLITE_DBCONFIG_ENABLE_FKEY) is True
raises(lambda: cx.getconfig(-1), ValueError, "unknown config 'op': -1")
cx.executescript('create table s1(a); insert into s1 values (1); -- trailing comment')
assert cx.execute('select * from s1').fetchall() == [(1,)]
cu = cx.cursor()
cu.close()
raises(lambda: cu.execute('select 1'), sqlite3.ProgrammingError, 'Cannot operate on a closed cursor.')
cx.close()
cx.close()
raises(lambda: cx.cursor(), sqlite3.ProgrammingError, 'Cannot operate on a closed database.')
"#;

#[test]
fn sqlite3_matches_the_oracle() {
    let mut interp = support::start(support::config(Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let unit = support::compile(vm, PROGRAM, "<sqlite3 test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}
