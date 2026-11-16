# Native builtins and standard library integration

Covers PLAN.md §2.9: native builtins and standard library integration.

Crates that must obey this contract: `builtins`, `vm`, `objects`.

Supporting research: `reports/06-calls-control.md` §3–4; `reports/03-tables-dicts.md` §3–4; `reports/00-synthesis.md`. PLAN.md wins wherever research disagrees.

- Native functions receive `(th, args: *const Value, nargs, kwnames)` pointing into the caller's stack window and return a `Value` or `Value::ERR`.
- Dunder dispatch goes through per-type slot tables filled at class creation and refreshed on type mutation.
- Pure-Python stdlib modules are loaded from the pinned CPython 3.14 `Lib/` directory unchanged. Their C accelerators are reimplemented natively in `crates/builtins` as needed.
