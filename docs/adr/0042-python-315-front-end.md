# 0042 — Python 3.15 front end: lazy imports, comprehension unpacking, new diagnostics

## Context

CPython 3.15.2 changes the grammar (`Grammar/python.gram`, diffed against 3.14.6), the AST
(`Parser/Python.asdl`: `Import`/`ImportFrom` gain `int? is_lazy`, `DictComp.value` becomes
`expr?`), the symbol table (`Python/symtable.c`), the code generator (`Python/codegen.c`,
`Python/compile.c`) and the pattern constant folder (`Python/ast_preprocess.c`). x2's front
end is a single-pass recursive-descent parser that reproduces CPython's two-pass PEG errors
(`docs/contracts/frontend.md`).

## Decision

- `lazy` is a soft keyword recognised only as the first token of `lazy import` / `lazy from`.
  `Stmt::Import`/`Stmt::ImportFrom` carry `is_lazy: bool`; an `int?` AST field reads `None`
  as 0, as `Python/Python-ast.c` does (this also fixes `ImportFrom(level=None)`).
- The symbol table raises the PEP 810 placement errors with CPython's precedence (a per-scope
  "inside `try`" flag first, then function, then class, then `*`).
- `IMPORT_NAME`'s C operand carries `level << 2 | mode` (ADR 0041). The compiler computes the
  mode as `codegen.c` does with `_PyCompile_InExceptionHandler`: a per-unit `try_depth`
  counts `try` bodies, `except` clauses and exceptional `finally` copies; every `Block`
  records the depth at entry, and `leave_blocks` compiles an inlined `finally` body with that
  depth, matching CPython's unwound fblock stack.
- PEP 798: list/set comprehensions and generator expressions accept a starred element; dict
  comprehensions accept `{**m for …}`. Codegen uses `LIST_EXTEND`, `SET_UPDATE`,
  `DICT_UPDATE`, and for generator expressions an inner `for` loop with plain `YIELD`
  (not delegation), exactly the 3.15 bytecode semantics.
- Second-pass-only `invalid_*` rules (dict unpacking in displays and comprehensions,
  unparenthesized conditionals after `*`/`**`, `a if b else *c`, `raise` without an
  expression, `assert x = y`, a trailing comma before a `with` colon, `case` outside `match`,
  `<>`, a mapping-pattern `**rest` before items, `from x lazy import y`) run through
  `Parser::second_pass`, which restores the furthest token so generic errors keep the
  first pass's location.
- `match` value patterns accept `+number` and fold it with `PyNumber_Positive`.
- Template-string `Interpolation.str` keeps the expression source as written, up to the `=`,
  `!`, `:` or `}` (3.15 no longer strips trailing whitespace).
- Symbol-table scope names are `<lambda>`, `<genexpr>`, `<listcomp>`, `<setcomp>`,
  `<dictcomp>`; an inlined comprehension's use of a free name bound in a non-class parent
  adds `USE` to the parent's symbol.

- Compile-time `SyntaxWarning`s are a channel of their own: `frontend::CompileWarning`
  (message, `lineno`, the `SyntaxError` raised instead, whether it is an escape sequence).
  The parser issues CPython's tokenizer and parser warnings (invalid escape sequences,
  numbers touching a keyword, `from . lazy import`) in CPython's order (a string group's own
  escapes after its format specifications', as the group action decodes them; second-pass
  rules issue none; backtracking cannot repeat one); `compiler::preprocess_warnings` issues
  PEP 765's `finally` warnings before the symbol table; code generation issues the literal
  checks of `Python/codegen.c` (none while compiling the exceptional copy of a `finally`
  body, as `c_disable_warning`; none after the first error). `compiler::compile_source`
  runs the whole pipeline. `vm::source::warn_compile` delivers them through
  `_warnings.warn_explicit(message, category, filename, lineno, module, None)` at every
  compile entry (`compile`/`exec`/`eval` with `module=`, `ast.parse`, compiling an AST,
  imports with the module name, scripts and `-c`); a warning the filters turn into an
  exception becomes its `SyntaxError`. Warnings are issued when x2 compiles, never when a
  code-cache entry is loaded (CPython: not when a `.pyc` is).
- `SyntaxError.text` follows `PyErr_ProgramTextObject` for errors raised after parsing
  (future statements, symbol table, compiler, warnings turned into errors): the line of the
  named file, `None` without one (`frontend::SyntaxError::source_text`).

## Evidence

All messages, locations, AST dumps and symbol dumps were probed on the 3.15.2 oracle
(`corpus/t0/py315/**`, `corpus/t5/py315_syntax_warnings/**`, the parser and compiler unit
tests); import modes were read from `dis` (`IMPORT_NAME` oparg bits 0-1) over every
placement (module, class, function, `try` body, `except`, `except*`, `else`, normal and
exceptional `finally`, `break`-inlined `finally`, `with`, star imports).

## Consequences

Deviations from CPython:
- Rules CPython 3.14 already had and x2 never implemented stay unimplemented, with their
  3.15 wording changes: the multi-line `invalid syntax. Perhaps you forgot a comma?`
  location, `':' expected after dictionary key`, `barry_as_FLUFL`, the `f-string: expecting
  '}' to close '{' on line N` tokenizer message (x2 reports the same line with its
  existing message).
- Warning locations used only when a warning becomes an error: an escape inside an f-string
  middle is placed at its backslash (CPython computes it from the string's end token), and a
  number touching a keyword ends one column later than CPython's empty range.
- `'%s' % (…)` is not rewritten into an f-string before the literal checks, so calling or
  indexing such an expression does not warn (CPython warns `'str' object is not callable`).
- A generator expression's `.0` holds the iterator, not the iterable (x2 does not expose
  `.0` through `f_locals`, so this is unobservable).
