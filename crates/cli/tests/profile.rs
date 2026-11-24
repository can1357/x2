//! Read x2's on-exit artifacts as a DevTools consumer would. These tests do not depend
//! on exact sample counts, heap addresses, or the wall clock in diagnostic filenames.

mod support;

use std::process::Command;

/// A loop-free callee gets its own time: frame changes are safepoints for the sampler in the
/// interpreter and in baseline code, and traces that inline the callee sample at its entry
/// and return.
#[test]
fn cpu_profile_charges_loop_free_callees_their_own_time() {
    let check = r#"
import json, subprocess, sys, tempfile
from pathlib import Path

program = 'def heavy(x):\n' + ''.join(f'    x = (x * {k} + 7) % 1000003\n' for k in range(3, 40)) + '''    return x

def light(x):
    return x + 1

def main():
    total = 0
    for i in range(200000):
        total += heavy(i)
        total += light(i)
    return total

main()
'''
for tier in ([], ['--jit=off', '--baseline=off'], ['--jit=off', '--baseline=always']):
    with tempfile.TemporaryDirectory() as tmp:
        result = subprocess.run([sys.executable, '-S', *tier, '--cpu-prof', '-c', program],
                                cwd=tmp, capture_output=True)
        assert result.returncode == 0, (tier, result.stderr)
        profile, = Path(tmp).glob('CPU.*.cpuprofile')
        hits = {}
        for node in json.loads(profile.read_bytes())['nodes']:
            name = node['callFrame']['functionName']
            hits[name] = hits.get(name, 0) + node['hitCount']
        # Most instructions run in `heavy`; without a safepoint in it, its time went to the
        # back edge of `main`.
        assert hits.get('heavy', 0) > 2 * (hits.get('main', 0) + hits.get('light', 0)), (tier, hits)
"#;
    let output = Command::new(support::x2())
        .env_remove("BUN_OPTIONS")
        .args(["-I", "-S", "-c", check])
        .output()
        .expect("run profile consumer");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn profile_files_describe_the_guest_and_preserve_its_exit_status() {
    let check = r#"
import json, os, subprocess, sys, tempfile
from pathlib import Path

def run(directory, options, code, *args, env=None):
    result = subprocess.run([sys.executable, *options, code, *args], cwd=directory,
                            capture_output=True, env=env)
    assert result.returncode == 23, (result.returncode, result.stderr)
    assert result.stdout == b'--heap-prof\n', result.stdout

with tempfile.TemporaryDirectory() as tmp:
    directory = Path(tmp)
    run(tmp, ['-S', '--heap-prof', '-c'], '''
import sys
ProfileMarker = type('Profile "marker"', (), {})
x = ProfileMarker()
x.child = ProfileMarker()
print(sys.argv[1])
sys.exit(23)
''', '--heap-prof')
    snapshot, = directory.glob('Heap.*.heapprofile')
    h = json.loads(snapshot.read_bytes())
    meta = h['snapshot']['meta']
    fields, edges = meta['node_fields'], meta['edge_fields']
    width, stride = len(fields), len(edges)
    nodes = h['nodes']
    assert len(nodes) == width * h['snapshot']['node_count']
    assert len(h['edges']) == stride * h['snapshot']['edge_count']
    assert sum(nodes[fields.index('edge_count')::width]) == h['snapshot']['edge_count']
    assert all(0 <= to < len(nodes) and to % width == 0
               for to in h['edges'][edges.index('to_node')::stride])
    assert sum(h['strings'][n] == 'Profile "marker"' for n in nodes[fields.index('name')::width]) >= 2
    assert list(directory.glob('*.md')) == []
    snapshot.unlink()

    env = dict(os.environ, BUN_OPTIONS='--cpu-prof --heap-prof')
    run(tmp, ['--cpu-prof-md', '--heap-prof-md', '-e'], '''
function profileLeaf() {
    const stop = Date.now() + 100;
    let n = 0;
    do {
        for (let i = 0; i < 4096; i++) n += i;
    } while (Date.now() < stop);
    return n;
}
function profileCaller() { profileLeaf(); }
profileCaller();
console.log(process.argv[1]);
// The runtime's options, as Bun and Node report them.
process.exit(process.execArgv.includes("--cpu-prof-md") && process.execArgv.includes("-e") ? 23 : 1);
''', '--heap-prof', env=env)
    binary, = directory.glob('CPU.*.cpuprofile')
    cpu_md, = directory.glob('CPU.*.md')
    heap_md, = directory.glob('Heap.*.md')
    assert not list(directory.glob('Heap.*.heapprofile'))
    assert 'profileLeaf' in cpu_md.read_text()
    # Markdown reference IDs lead to the corresponding nodes in the same file.
    import re
    heap_text = heap_md.read_text()
    link = re.search(r'\]\(#(node-\d+)\)', heap_text)
    assert link and ('id="' + link[1] + '"') in heap_text
    cpu = json.loads(binary.read_bytes())
    nodes = {n['id']: n for n in cpu['nodes']}
    samples = set(cpu['samples'])
    assert samples <= nodes.keys() and len(cpu['samples']) == len(cpu['timeDeltas'])
    assert cpu['endTime'] >= cpu['startTime'] and all(t >= 0 for t in cpu['timeDeltas'])
    assert any(nodes[child]['callFrame']['functionName'].endswith('profileLeaf') and child in samples
               for n in nodes.values() if n['callFrame']['functionName'].endswith('profileCaller')
               for child in n.get('children', []))

with tempfile.TemporaryDirectory() as tmp:
    directory = Path(tmp)
    (directory / 'profile.test.ts').write_text('''
import { test } from "bun:test";
import { writeFileSync } from "node:fs";
process.on("exit", () => writeFileSync("exit-listener", "unexpected"));
test("--heap-prof", () => writeFileSync("tested", "ok"));
''')
    result = subprocess.run([sys.executable, 'test', '--cpu-prof-md', '--isolate', '-t', '--heap-prof'],
                            cwd=tmp, capture_output=True)
    assert result.returncode == 0, result.stderr
    assert (directory / 'tested').read_text() == 'ok'
    assert not (directory / 'exit-listener').exists()
    assert len(list(directory.glob('CPU.*.md'))) == 2  # parent and isolated worker
    assert not list(directory.glob('Heap.*'))  # the test name wasn't a switch
"#;
    let output = Command::new(support::x2())
        .env_remove("BUN_OPTIONS")
        .args(["-I", "-S", "-c", check])
        .output()
        .expect("run profile consumer");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
