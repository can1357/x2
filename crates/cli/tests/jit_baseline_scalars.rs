//! Exact scalar templates must execute (not merely compile) and leave user protocols untouched.

use std::process::Command;

fn run(source: &str) -> (String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(["--jit=off", "--baseline=always", "--jit-dump=trace", "-S", "-c", source])
        .output()
        .expect("run x2");
    let log = String::from_utf8(output.stderr).expect("stderr");
    assert!(output.status.success(), "{log}");
    (String::from_utf8(output.stdout).expect("stdout"), log)
}

#[test]
fn exact_scalars_stay_in_baseline() {
    let (out, log) = run(r#"
def divs(x, y): return +x, x % y, x // y
def truth(x): return not not x, not x, 1 if x else 0
def cmp(x, y): return x < y, x == y, x != y
def edges(x): return ~x, 2 < x, x < 2, 1 if 2 < x else 0
def member(k, d): return k in d, 'b' not in d, 1 if 'a' in d else 0
nan = float('nan')
text = ''.join(['界', '文'])
for _ in range(64):
    a = divs(5.5, -2), divs(-0.0, 3), divs(8.0, -2), divs(-1, 2.5)
    # dict(x=1), not a literal: a literal's values live inline behind its frozen template,
    # whose length the template leaves to the generic path.
    b = [truth(x) for x in (nan, -0.0, '', text, {}, dict(x=1))]
    c = cmp(nan, 0), cmp(2**100+1, float(2**100)), cmp(text, '界文'), cmp(True, 1)
    d = edges(-(2**46)), edges(3)
    e = member('a', {'a': 1}), member('a', {'b': 2})
print(a, b, c, d, e, sep='\n')
"#);
    assert_eq!(out, concat!(
        "((5.5, -0.5, -3.0), (-0.0, 0.0, -0.0), (8.0, -0.0, -4.0), (-1, 1.5, -1.0))\n",
        "[(True, False, 1), (False, True, 0), (False, True, 0), (True, False, 1), (False, True, 0), (True, False, 1)]\n",
        "((False, False, True), (False, False, True), (False, True, False), (False, True, False))\n",
        "((70368744177663, False, True, 0), (-4, True, False, 1))\n",
        "((True, True, 1), (False, False, 0))\n",
    ), "{log}");
    for name in ["divs", "truth", "cmp", "edges", "member"] {
        assert!(log.contains(&format!("[baseline] compile {name}:")), "{log}");
    }
    for op in ["POS", "INVERT", "BOOL", "NOT", "MODVV", "FLOORDIVVV", "CMP_LT", "CMP_EQ", "CMP_NE", "CMP_K", "BR_CMP_VK"] {
        assert!(!log.contains(&format!("[baseline] steps {op}:")), "unexpected dispatch of {op}:\n{log}");
    }
}

#[test]
fn misses_run_the_original_protocol_once() {
    let (out, log) = run(r#"
seen = []
class Hooks(int):
    def __gt__(self, left): seen.append('gt'); return 'rich'
    def __bool__(self): seen.append('bool'); raise ValueError
    def __pos__(self): seen.append('pos'); return 'positive'
    def __invert__(self): seen.append('invert'); return 'inverted'
    def __rmod__(self, left): seen.append('rmod'); return left

def compare(x): return 2 < x
def truth(x): return not x
def unary(x): return +x, ~x
def rem(x, y): return x % y
def quo(x, y): return x // y
for _ in range(64):
    compare(5); truth(0); unary(4); rem(3, 2.0); quo(3, 2.0)
x = Hooks(5)
print(compare(x), unary(x), rem(7, x))
try: truth(x)
except ValueError: pass
for fn in (rem, quo):
    try: fn(5.0, -0.0)
    except ZeroDivisionError: seen.append('zero')
print(seen)
"#);
    assert_eq!(out, "rich ('positive', 'inverted') 7\n['gt', 'pos', 'invert', 'rmod', 'bool', 'zero', 'zero']\n", "{log}");
    assert!(log.contains("[baseline] steps CMP_K: 0 generic, 1 template misses"), "{log}");
}
