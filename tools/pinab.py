#!/usr/bin/env python3
"""tools/pinab.py ROUNDS LABEL=BIN[,FLAG...] LABEL=BIN... -- KERNEL...: A/B cycles on a quiet core.

Each round, for each kernel, runs every config once (order alternating per round) pinned with
`taskset` to the logical CPU of the physical core whose two hyperthreads were least busy over
the previous 300 ms (from /proc/stat), counting user-mode cycles, instructions and L1-icache
misses with `perf stat`. Prints min and median per kernel and config, and the idle share of
the chosen cores' siblings."""
import os, re, statistics, subprocess, sys, tempfile, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
rounds = int(sys.argv[1])
args = sys.argv[2:]
split = args.index('--')
configs = []
for spec in args[:split]:
    label, rest = spec.split('=', 1)
    parts = rest.split(',')
    configs.append((label, parts[0], parts[1:]))
kernels = args[split + 1:]
ENV = {**os.environ, 'PYTHONHASHSEED': '0', 'X2_CODE_CACHE': '0'}


def siblings():
    pairs = set()
    for cpu in range(os.cpu_count()):
        path = f'/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list'
        text = open(path).read().strip()
        members = sorted(int(x) for x in re.split('[,-]', text))
        pairs.add(tuple(members))
    return sorted(pairs)


PAIRS = siblings()


def busy():
    times = {}
    for line in open('/proc/stat'):
        if line.startswith('cpu') and line[3].isdigit():
            fields = line.split()
            values = list(map(int, fields[1:]))
            times[int(fields[0][3:])] = (sum(values), values[3] + values[4])
    return times


def quiet_cpu():
    first = busy()
    time.sleep(0.3)
    second = busy()
    def load(cpu):
        total = second[cpu][0] - first[cpu][0]
        idle = second[cpu][1] - first[cpu][1]
        return 1 - idle / total if total else 1
    pair = min(PAIRS, key=lambda p: sum(load(c) for c in p))
    return pair[0], max(load(c) for c in pair)


stat = tempfile.mkstemp(prefix='pinab-')[1]
results = {}
loads = []
for round_number in range(rounds):
    for kernel in kernels:
        order = configs if round_number % 2 == 0 else configs[::-1]
        for label, binary, flags in order:
            cpu, load = quiet_cpu()
            loads.append(load)
            cmd = ['taskset', '-c', str(cpu), 'perf', 'stat', '-x,', '-o', stat, '-e',
                   'cycles:u,instructions:u,L1-icache-load-misses:u', binary, *flags]
            cmd.append(f'{ROOT}/bench/{kernel}.py' if not kernel.startswith('-c') else kernel)
            if kernel.startswith('-c'):
                cmd[-1:] = ['-c', kernel[3:]]
            subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=ENV,
                           timeout=300)
            text = open(stat).read()
            row = {}
            for name in ('cycles', 'instructions', 'L1-icache-load-misses'):
                m = re.search(rf'^(\d+),[^\n]*{name}', text, re.M)
                row[name] = int(m.group(1)) if m else None
            results.setdefault((kernel, label), []).append(row)
os.unlink(stat)
print(f'rounds={rounds} worst sibling-pair load at launch: median {statistics.median(loads):.2f}, max {max(loads):.2f}')
print(f"{'kernel':22}{'config':8}{'cyc min':>12}{'cyc med':>12}{'ins min':>14}{'icmiss med':>12}")
for kernel in kernels:
    base = None
    for label, _, _ in configs:
        rows = [r for r in results[kernel, label] if r['cycles']]
        cyc = [r['cycles'] for r in rows]
        line = f'{kernel:22}{label:8}{min(cyc)/1e6:12.1f}{statistics.median(cyc)/1e6:12.1f}{min(r["instructions"] for r in rows)/1e6:14.1f}{statistics.median(r["L1-icache-load-misses"] for r in rows)/1e6:12.2f}'
        if base is None:
            base = (min(cyc), statistics.median(cyc))
        else:
            line += f'   min {100*(min(cyc)/base[0]-1):+.1f}%  med {100*(statistics.median(cyc)/base[1]-1):+.1f}%'
        print(line)
