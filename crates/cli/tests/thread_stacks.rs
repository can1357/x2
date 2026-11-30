//! Value stacks of ended threads go back to a pool for the next thread (docs/contracts/vm.md
//! §2.2): threads that ran deep (their stack released page by page) and
//! shallow (zeroed in place) alternate, one at a time and then 40 at once (more than the pool
//! keeps), each collecting after its recursion, so a reused stack that kept a stale value
//! below the collector's scan or lost a zero bottom sentinel fails the run or its sums.

mod support;

use std::process::Command;

const SCRIPT: &str = "\
import gc, threading

def deep(n):
    a = b = c = d = [n]
    return 0 if n == 0 else deep(n - 1) + 1 + len(a) - len(b) + len(c) - len(d)

results = []

def work(i):
    depth = 900 if i % 3 == 0 else 5
    held = [object() for _ in range(3)]
    found = deep(depth)
    gc.collect()
    results.append((i, found, len(held)))

for i in range(40):
    t = threading.Thread(target=work, args=(i,))
    t.start()
    t.join()
batch = [threading.Thread(target=work, args=(i,)) for i in range(40, 80)]
for t in batch:
    t.start()
for t in batch:
    t.join()
print(sorted(results) == [(i, 900 if i % 3 == 0 else 5, 3) for i in range(80)])
";

#[test]
fn reused_thread_stacks_run_like_fresh_ones() {
    for flags in [&[][..], &["--jit=off"][..], &["--jit-stress"][..]] {
        let output = Command::new(support::x2())
            .args(flags)
            .args(["-c", SCRIPT])
            .output()
            .expect("run x2");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{flags:?}: {stderr}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "True\n", "{flags:?}: {stderr}");
    }
}
