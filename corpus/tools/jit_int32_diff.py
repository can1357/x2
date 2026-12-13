"""Compare generated JS integer loops with Node. Reproduce with --seed N --count 1."""

import argparse
import os
import random
import subprocess
import tempfile
from pathlib import Path


EDGES = (0, 1, -1, 7, 16, 31, 32, 33, 63, 64, 65535, 2**31 - 1, -(2**31), 2**32 - 1)
ARRAYS = ('Int8', 'Uint8', 'Int16', 'Uint16', 'Int32', 'Uint32')


def generate(seed: int) -> str:
    rng = random.Random(seed)
    lanes = rng.randint(1, 8)
    size = rng.randint(17, 48)
    names = [f'x{i}' for i in range(2 * lanes)]
    body = [f'function f{seed}(k) {{']
    for name in names:
        body.append(f'  let {name} = (k + {rng.randrange(2**32)}) | 0;')
    typed = seed % 2 == 1
    if typed:
        body.append(f'  const a = new {rng.choice(ARRAYS)}Array({size});')
        body.append(f'  for (let j = 0; j < {size}; j++) a[j] = k ^ (j << 25);')
    body.append(f'  for (let i = 0; i < {size}; i++) {{')
    # Repeat one operation chain across lanes to create many simultaneous PHIs.
    chain = [rng.choice(('+', '-', '^', '|', '&', '~', '<<', '>>', '>>>', 'imul'))
             for _ in range(rng.randint(1, 7))]
    for x, y in zip(names[::2], names[1::2]):
        value = x
        for op in chain:
            rhs = rng.choice([y, rng.choice(names), 'i', str(rng.choice(EDGES)),
                              'a[i]' if typed else 'k'])
            if op == '~':
                value = f'~{value}'
            elif op == 'imul':
                value = f'Math.imul({value}, {rhs})'
            else:
                value = f'({value} {op} {rhs})'
                if op in ('+', '-'):
                    value = f'({value} | 0)'
        body.append(f'    {x} = {value} | 0;')
        body.append(f'    {y} = {x} {rng.choice(("^", "|", "&"))} {y};')
    if typed:
        body.append(f'    a[i] = {rng.choice(names)} ^ a[i];')
    body.append('  }')
    output = ', '.join(names) + (", a.join(',')" if typed else '')
    body.append(f"  return [{output}].join(',');")
    body.append('}')
    body.append(f'console.log({seed}, f{seed}({rng.choice(EDGES)}), f{seed}(-123456789));')
    return '\n'.join(body) + '\n'


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--seed', type=int, default=0)
    parser.add_argument('--count', type=int, default=4096)
    parser.add_argument('--x2', default='target/release/x2')
    args = parser.parse_args()
    if args.seed < 0 or args.count < 1:
        parser.error('expected a nonnegative seed and positive count')
    os.environ.setdefault('X2_JIT_VEC', '0')
    x2 = [args.x2, '--jit=on', '--baseline=off', '--jit-hotloop=3']
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / 'loops.js'
        stop = args.seed + args.count
        for start in range(args.seed, stop, 32):
            seeds = range(start, min(start + 32, stop))
            path.write_text(''.join(map(generate, seeds)), encoding='utf-8')
            try:
                expected = subprocess.check_output(['node', path], timeout=10).splitlines()
                actual = subprocess.check_output([*x2, path], timeout=10).splitlines()
            except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as exc:
                raise SystemExit(f'--seed {start} --count {len(seeds)}: {exc}') from exc
            if expected != actual:
                for i, seed in enumerate(seeds):
                    if expected[i:i + 1] != actual[i:i + 1]:
                        print(generate(seed))
                        raise SystemExit(f'seed {seed}: node={expected[i:i+1]} x2={actual[i:i+1]}')
                raise SystemExit(f'extra output at batch {start}: {actual[len(seeds):]}')
    print(f'{args.count} programs matched Node (seeds {args.seed}..{stop - 1})')


if __name__ == '__main__':
    main()
