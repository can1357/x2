# RUN: --jit=on --baseline=off --jit-hotloop=50 %s ir
# RUN: --jit=off --baseline=off %s off
# RUN: --jit=off --baseline=off %s bytecode
# STDOUT: ok.out

import _jit as jit
import _x2 as code
import sys


def hot(n):
    i = total = 0
    while i < n:
        total += (i + 0) & 3
        i += 1
    return total


def empty(n):
    i = 0
    while i < n:
        i += 1
    return i


def loop_trace(fn):
    return next(t for t in jit.traces_of(fn) if t.kind == 'loop' and not t.retired)


def trace_reports():
    jit.opt('noentry', 'nofast', 'noside')
    jit.retain('asm')
    jit.events()  # Enable the queue and discard anything emitted during startup.
    print('@@begin', file=sys.stderr, flush=True)
    assert hot(4000) == 6000
    trace = loop_trace(hot)
    info = trace.info()
    before = {row['exit']: row['count'] for row in trace.exits()}
    assert hot(4000) == 6000
    assert any(row['count'] > before[row['exit']] for row in trace.exits())
    events = jit.events()
    print('@@end', file=sys.stderr, flush=True)
    jit.dump('')

    assert isinstance(trace, jit.Trace)
    assert jit.trace(trace.id).id == jit.trace_at(hot, trace.anchor).id == trace.id
    assert any(t.id == trace.id for t in jit.traces())
    assert trace.code is hot.__code__ and trace.parent is None
    assert info['root'] == trace.id and info['entries'] + info['fast_entries'] > 0
    assert info['bytes'] == len(trace.mcode()) > 0
    install = next(e for e in events if e['kind'] == 'install' and e['trace'] == trace.id)
    assert (install['trace_kind'], install['code'], install['pc'], install['exits'], install['bytes'], install['link']) == (
        trace.kind, trace.code, trace.anchor, len(before), info['bytes'], info['link'],
    )
    for event in events:
        print('@@event ' + event['text'])
    print(f'@@install install trace {trace.id}: {trace.kind} at pc {trace.anchor}, {len(before)} exits, {info["bytes"]} bytes')
    rendered = trace.render()
    assert rendered.startswith(f'=== {trace.title}: {info["bytes"]} bytes at {info["address"]:#x}\n')
    print('@@render')
    print(rendered, end='')
    print('@@end-render')


def inline_ir():
    jit.opt('+fold', 'noentry', 'noside', 'nofast')
    jit.retain('ir')
    expected = hot(4000)
    assert expected == 6000
    trace = loop_trace(hot)
    replaced = trace.reinstall(trace.ir())
    assert replaced.id != trace.id and replaced.anchor == trace.anchor
    assert trace.retired and jit.trace_at(hot, replaced.anchor).id == replaced.id
    assert hot(4000) == expected and any(row['count'] > 0 for row in replaced.exits())
    anchor = replaced.anchor

    def record(fold):
        jit.flush()
        assert jit.opt(fold)['fold'] == (fold == '+fold')
        jit.capture(hot, anchor)
        assert hot(4000) == expected
        result = jit.captured()
        assert result is not None and 'plain' in result, result
        assert jit.captured() is None
        return result['plain']

    folded = record('+fold')
    unfolded = record('-fold')
    assert unfolded.count(' ADDOV ') > folded.count(' ADDOV '), (folded, unfolded)


def no_engine_fault(body, text='no JIT engine'):
    try:
        body()
    except RuntimeError as error:
        assert str(error) == text, error
    else:
        raise AssertionError('expected RuntimeError: ' + text)


def no_engine():
    assert not jit.enabled() and jit.tiers() == {'jit': False, 'baseline': False}
    for body in (
        jit.stats, jit.options, jit.traces, lambda: jit.trace(1), lambda: jit.traces_of(empty),
        lambda: jit.trace_at(empty, 0), lambda: jit.baseline(empty), lambda: jit.tier(empty),
        jit.tier_here, lambda: jit.disasm(b''), jit.events, lambda: jit.on(empty),
        lambda: jit.off(empty), lambda: jit.no_inline(empty), lambda: jit.trip(empty),
        lambda: jit.trip_loop(empty, 0), jit.flush, lambda: jit.compile_baseline(empty),
        lambda: jit.drop_baseline(empty), lambda: jit.opt('-fold'), lambda: jit.dump(''),
        lambda: jit.retain('ir'), lambda: jit.attach(empty), lambda: jit.detach(empty),
        lambda: jit.capture(empty), jit.captured, lambda: jit.install_ir(1, ''),
    ):
        no_engine_fault(body)


def counter_reports(keys, scope):
    import math

    names = set(keys.split())
    before = code.counters()
    assert empty(10000) == 10000
    after = code.counters()
    assert before['scope'] == after['scope'] == (None if scope == 'none' else scope)
    for report in (before, after):
        assert set(report) == names | {'scope', 'available'}
        available = set(report['available'])
        assert available <= names and len(available) == len(report['available'])
        for name in names:
            value = report[name]
            if name in available:
                assert isinstance(value, int) and value >= 0, (name, value)
            else:
                assert value is None, (name, value)
    for name in before['available']:
        assert name in after['available'] and after[name] >= before[name], (name, before[name], after[name])

    calls = []

    def record(n, marker):
        calls.append((n, marker))
        return empty(n)

    if 'user_ns' in after['available']:
        assert math.isfinite(code.measure_by('user_ns', record, 3, 6, 'selected'))
        assert calls == [(3, 'selected'), (3, 'selected'), (6, 'selected')]
    if 'instructions' in after['available']:
        calls.clear()
        assert math.isfinite(code.measure(record, 3, 6, 'default'))
        assert calls == [(3, 'default'), (3, 'default'), (6, 'default')]
    calls.clear()
    unsupported = 'thread_cycles' if scope == 'thread' else 'branches'
    assert after[unsupported] is None
    no_engine_fault(lambda: code.measure_by(unsupported, record, 3, 6, 'unsupported'),
                    f'no {unsupported} counter')
    assert not calls
    try:
        code.measure_by('scope', record, 3, 6, 'unknown')
    except ValueError as error:
        assert str(error) == 'unknown performance counter'
        assert not calls
    else:
        raise AssertionError('metadata is not a counter')


def measure(tier):
    if tier == 'baseline':
        jit.compile_baseline(empty)
        assert jit.tier(empty) == 'baseline'
    elif tier == 'trace':
        jit.opt('noentry', 'noside', 'nofast')
        assert empty(4000) == 4000
        loop_trace(empty)
    else:
        assert tier == 'interp' and not jit.enabled()
    if code.instructions() is None:
        no_engine_fault(lambda: code.measure(empty, 100000, 400000), 'no instruction counter')
        print('@@measure unsupported')
    else:
        print('@@measure', code.measure(empty, 100000, 400000))


def bytecode():
    import colorsys
    import fnmatch
    import io
    import marshal
    import re
    import shlex
    import textwrap

    def dis(fn):
        stream = io.StringIO()
        code.dis(fn, file=stream)
        return stream.getvalue()

    for fn in (colorsys.rgb_to_hsv, fnmatch.translate, shlex.quote, textwrap.dedent):
        rebuilt = code.assemble(dis(fn))
        # marshal serializes the exact CodeUnit returned by vm::code::to_unit.
        assert marshal.dumps(rebuilt) == marshal.dumps(fn.__code__), fn.__qualname__

    def change(a, b):
        return a + b

    listing = dis(change)
    rebuilt = code.assemble(listing)
    assert code.function_of(rebuilt)(9, 4) == change(9, 4) == 13
    match = re.search(r'^ +([0-9]+) +[0-9-]+ +(I?ADDVV r[0-9]+, r[0-9]+, r[0-9]+)', listing, re.M)
    assert match, listing
    pc, instruction = match.groups()
    patched = code.patch(change, {int(pc): instruction.replace('ADDVV', 'SUBVV')})
    assert change.__code__ is patched and change(9, 4) == 5
    assert code.function_of(rebuilt)(9, 4) == 13


mode = sys.argv[1]
if mode == 'trace':
    trace_reports()
elif mode == 'ir':
    inline_ir()
elif mode == 'off':
    no_engine()
elif mode == 'counters':
    counter_reports(sys.argv[2], sys.argv[3])
elif mode == 'measure':
    measure(sys.argv[2])
elif mode == 'bytecode':
    bytecode()
else:
    raise AssertionError(mode)
print('ok')
