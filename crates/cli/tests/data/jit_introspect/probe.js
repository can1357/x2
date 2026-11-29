// RUN: --jit=on --baseline=off --jit-hotloop=50 %s ir
// RUN: --jit=off --baseline=off %s off
// STDOUT: ok.out

import * as jit from 'x2:jit';
import * as code from 'x2:code';

function assert(condition, message) {
    if (!condition) throw new Error(message);
}

function hot(n) {
    let i = 0, total = 0;
    while (i < n) {
        total += (i + 0) & 3;
        i += 1;
    }
    return total;
}

function empty(n) {
    let i = 0;
    while (i < n) i += 1;
    return i;
}

function loopTrace(fn) {
    const trace = jit.tracesOf(fn).find(t => t.kind === 'loop' && !t.retired);
    assert(trace !== undefined, 'expected a live loop trace for ' + fn.name);
    return trace;
}

function traceReports() {
    jit.opt('noentry', 'nofast', 'noside');
    jit.retain('asm');
    jit.events(); // Enable the queue and discard anything emitted during startup.
    console.error('@@begin');
    assert(hot(4000) === 6000, 'first result');
    const trace = loopTrace(hot);
    const info = trace.info();
    const before = trace.exits();
    assert(hot(4000) === 6000, 'second result');
    assert(trace.exits().some((row, index) => row.exit === before[index].exit && row.count > before[index].count),
        'a trace exit count increases');
    const events = jit.events();
    console.error('@@end');
    jit.dump('');

    assert(trace instanceof jit.Trace, 'Trace class');
    assert(jit.trace(trace.id).id === trace.id && jit.traceAt(hot, trace.anchor).id === trace.id,
        'lookups agree');
    assert(jit.traces().some(t => t.id === trace.id), 'trace enumerated');
    assert(jit.tracesOf(trace.code).some(t => t.id === trace.id) && trace.parent === null, 'root code');
    assert(info.root === trace.id && info.entries + info.fastEntries > 0, 'root and entry counters');
    const bytes = trace.mcode();
    assert(bytes instanceof Uint8Array && bytes.length > 0 && bytes.length === info.bytes, 'native code bytes');
    const install = events.find(e => e.kind === 'install' && e.trace === trace.id);
    assert(install !== undefined && install.traceKind === trace.kind && install.code === trace.code &&
        install.pc === trace.anchor && install.exits === before.length && install.bytes === info.bytes &&
        install.link === info.link, 'typed install event agrees with trace handle');
    for (const event of events) console.log('@@event ' + event.text);
    console.log(`@@install install trace ${trace.id}: ${trace.kind} at pc ${trace.anchor}, ${before.length} exits, ${info.bytes} bytes`);
    const rendered = trace.render();
    const header = `=== ${trace.title}: ${info.bytes} bytes at 0x${info.address.toString(16)}\n`;
    assert(rendered.startsWith(header) && rendered.endsWith('\n'), 'render header and newline');
    console.log('@@render');
    console.log(rendered.slice(0, -1));
    console.log('@@end-render');
}

function inlineIr() {
    jit.opt('+fold', 'noentry', 'noside', 'nofast');
    jit.retain('ir');
    const expected = hot(4000);
    assert(expected === 6000, 'original output');
    const trace = loopTrace(hot);
    const replaced = trace.reinstall(trace.ir());
    assert(replaced.id !== trace.id && replaced.anchor === trace.anchor && trace.retired, 'trace replaced');
    assert(jit.traceAt(hot, replaced.anchor).id === replaced.id && hot(4000) === expected &&
        replaced.exits().some(row => row.count > 0), 'reinstalled output');
    const anchor = replaced.anchor;

    function record(fold) {
        jit.flush();
        assert(jit.opt(fold).fold === (fold === '+fold'), 'fold option');
        jit.capture(hot, anchor);
        assert(hot(4000) === expected, 'capture preserves output');
        const result = jit.captured();
        assert(result !== null && 'plain' in result, 'one captured recording');
        assert(jit.captured() === null, 'captured() drains');
        return result.plain;
    }

    const folded = record('+fold');
    const unfolded = record('-fold');
    assert(unfolded.split(' ADDOV ').length > folded.split(' ADDOV ').length,
        'folding addition by zero changes IR\n' + folded + '\n' + unfolded);
}

function runtimeFault(body, text = 'no JIT engine') {
    try {
        body();
    } catch (error) {
        assert(error instanceof Error && error.name === 'Error' && error.message === text,
            'expected Error: ' + text + ', got ' + error);
        return;
    }
    throw new Error('expected Error: ' + text);
}

function noEngine() {
    const tiers = jit.tiers();
    assert(jit.enabled() === false && tiers.jit === false && tiers.baseline === false, 'engine absent');
    for (const body of [
        jit.stats, jit.options, jit.traces, () => jit.trace(1), () => jit.tracesOf(empty),
        () => jit.traceAt(empty, 0), () => jit.baseline(empty), () => jit.tier(empty),
        jit.tierHere, () => jit.disasm(new Uint8Array()), jit.events, () => jit.on(empty),
        () => jit.off(empty), () => jit.noInline(empty), () => jit.trip(empty),
        () => jit.tripLoop(empty, 0), jit.flush, () => jit.compileBaseline(empty),
        () => jit.dropBaseline(empty), () => jit.opt('-fold'), () => jit.dump(''),
        () => jit.retain('ir'), () => jit.attach(empty), () => jit.detach(empty),
        () => jit.capture(empty), jit.captured, () => jit.installIr(1, ''),
    ]) runtimeFault(body);
}

function counterReports(keys, scope) {
    const names = keys.split(' ').map(name => name.replace(/_([a-z])/g, (_, c) => c.toUpperCase()));
    const before = code.counters();
    assert(empty(10000) === 10000, 'loop completed');
    const after = code.counters();
    assert(before.scope === after.scope && after.scope === (scope === 'none' ? null : scope), 'scope');
    for (const report of [before, after]) {
        const reportKeys = Object.keys(report);
        assert(reportKeys.length === names.length + 2 && reportKeys.includes('scope') &&
            reportKeys.includes('available'), 'exact counter metadata');
        assert(Array.isArray(report.available), 'available is an array');
        assert(report.available.every(name => names.includes(name)) &&
            new Set(report.available).size === report.available.length, 'distinct camelCase counter names');
        for (const name of names) {
            assert(reportKeys.includes(name), 'missing key: ' + name);
            const value = report[name];
            if (report.available.includes(name)) {
                assert(typeof value === 'number' && Number.isFinite(value) && value >= 0, name + ': ' + value);
            } else {
                assert(value === null, name + ': should be unavailable');
            }
        }
    }
    for (const name of before.available) {
        assert(after.available.includes(name) && after[name] >= before[name], name + ': counter decreased');
    }

    const calls = [];
    function record(n, marker) {
        calls.push(n + ':' + marker);
        return empty(n);
    }
    if (after.available.includes('userNs')) {
        assert(Number.isFinite(code.measureBy('userNs', record, 3, 6, 'selected')), 'selected result');
        assert(calls.join(',') === '3:selected,3:selected,6:selected', 'selected counter warm-up and argument forwarding');
    }
    if (after.available.includes('instructions')) {
        calls.length = 0;
        assert(Number.isFinite(code.measure(record, 3, 6, 'default')), 'default result');
        assert(calls.join(',') === '3:default,3:default,6:default', 'instruction counter warm-up and argument forwarding');
    }
    calls.length = 0;
    const unsupported = scope === 'thread' ? 'threadCycles' : 'branches';
    assert(after[unsupported] === null, 'unavailable on this host');
    runtimeFault(() => code.measureBy(unsupported, record, 3, 6, 'unsupported'),
        scope === 'thread' ? 'no thread_cycles counter' : 'no branches counter');
    assert(calls.length === 0, 'unavailable measurement does not call the callback');
    let rejected = false;
    try {
        code.measureBy('scope', record, 3, 6, 'unknown');
    } catch (error) {
        assert(error instanceof RangeError && error.message === 'unknown performance counter', 'unknown name rejected');
        rejected = true;
    }
    assert(rejected && calls.length === 0, 'metadata is not a counter');
}

function measure(tier) {
    if (tier === 'baseline') {
        jit.compileBaseline(empty);
        assert(jit.tier(empty) === 'baseline', 'baseline installed');
    } else if (tier === 'trace') {
        jit.opt('noentry', 'noside', 'nofast');
        assert(empty(4000) === 4000, 'warmup result');
        loopTrace(empty);
    } else {
        assert(tier === 'interp' && !jit.enabled(), 'interpreter only');
    }
    if (code.instructions() === null) {
        runtimeFault(() => code.measure(empty, 100000, 400000), 'no instruction counter');
        console.log('@@measure unsupported');
    } else {
        console.log('@@measure ' + code.measure(empty, 100000, 400000));
    }
}

function bytecode(listing) {
    const original = code.assemble(listing);
    const change = code.functionOf(original);
    assert(change(9, 4) === 13, 'assembled addition');
    const instruction = /^ +(\d+) +[\d-]+ +(JS_BINOP r\d+, r\d+, r\d+ \+X )ADD$/m.exec(listing);
    assert(instruction !== null, 'JS addition in listing: ' + listing);
    const patched = code.patch(original, { [Number(instruction[1])]: instruction[2] + 'SUB' });
    assert(code.functionOf(patched)(9, 4) === 5 && change(9, 4) === 13, 'one patched instruction');
}

switch (process.argv[2]) {
    case 'trace': traceReports(); break;
    case 'ir': inlineIr(); break;
    case 'off': noEngine(); break;
    case 'counters': counterReports(process.argv[3], process.argv[4]); break;
    case 'measure': measure(process.argv[3]); break;
    case 'bytecode': bytecode(process.argv[3]); break;
    default: throw new Error('unknown probe ' + process.argv[2]);
}
console.log('ok');
