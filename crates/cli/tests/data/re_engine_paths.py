# RUN: %tiers %s
"""`re` searches through the shared engine's per-call entries, hot enough for its native
tier: match/fullmatch at a position whose first character rejects or starts a match, lazy
runs before `$` and `\\Z` (with and without MULTILINE), captures, and empty matches."""

import re

LIST = re.compile(r"( {0,3})([*+-]|\d{1,9}[.)])(?:[ \t]+|(?=\n|$))(.*?)(?:\n|$)$")
HEAD = re.compile(r"#{1,6} (.*?)$", re.M)
LAZY = re.compile(r"(\w+?)(?:px|em|\Z)")
EMPTY = re.compile(r"(?:x|)(y?)")
WORD = re.compile(r"[a-z]+\d")

LINES = ["- item text here\n", "* starred", "   + spaced\n", "1. one\n", "12) two", "not a list\n",
         "-", "- multi\nline\n", "# Heading\n", "x", "xy", "", "abc1 zz9"]


def spans(m):
    return None if m is None else (m.span(), m.groups())


def run():
    out = []
    for line in LINES:
        row = []
        for pos in range(len(line) + 1):
            row.append((pos, spans(LIST.match(line, pos)), spans(EMPTY.match(line, pos)),
                        spans(WORD.match(line, pos)), spans(WORD.fullmatch(line, pos)),
                        spans(HEAD.search(line, pos)), spans(LAZY.search(line, pos))))
        out.append((line, row))
    return out


first = run()
for _ in range(300):
    assert run() == first
for line, row in first:
    print(repr(line), row[0], row[-1], sum(1 for r in row if r[1] or r[3]))
doc = "# Title\nfirst line\n- item one\n\n## Sub *x*\nlast 12px 3em tail"
print([m.groups() for m in HEAD.finditer(doc)], [m.group(1) for m in LAZY.finditer(doc)])
print(re.findall(r"^(.*?)$", doc, re.M), re.findall(r"(.*?)$", doc))
# STDOUT: '- item text here\n' (0, ((0, 17), ('', '-', 'item text here')), ((0, 0), ('',)), None, None, None, ((2, 6), ('it',))) (17, None, ((17, 17), ('',)), None, None, None, None) 1
# STDOUT: '* starred' (0, ((0, 9), ('', '*', 'starred')), ((0, 0), ('',)), None, None, None, ((2, 9), ('starred',))) (9, None, ((9, 9), ('',)), None, None, None, None) 1
# STDOUT: '   + spaced\n' (0, ((0, 12), ('   ', '+', 'spaced')), ((0, 0), ('',)), None, None, None, None) (12, None, ((12, 12), ('',)), None, None, None, None) 4
# STDOUT: '1. one\n' (0, ((0, 7), ('', '1.', 'one')), ((0, 0), ('',)), None, None, None, None) (7, None, ((7, 7), ('',)), None, None, None, None) 1
# STDOUT: '12) two' (0, ((0, 7), ('', '12)', 'two')), ((0, 0), ('',)), None, None, None, ((4, 7), ('two',))) (7, None, ((7, 7), ('',)), None, None, None, None) 2
# STDOUT: 'not a list\n' (0, None, ((0, 0), ('',)), None, None, None, None) (11, None, ((11, 11), ('',)), None, None, None, None) 0
# STDOUT: '-' (0, ((0, 1), ('', '-', '')), ((0, 0), ('',)), None, None, None, None) (1, None, ((1, 1), ('',)), None, None, None, None) 1
# STDOUT: '- multi\nline\n' (0, None, ((0, 0), ('',)), None, None, None, None) (13, None, ((13, 13), ('',)), None, None, None, None) 0
# STDOUT: '# Heading\n' (0, None, ((0, 0), ('',)), None, None, ((0, 9), ('Heading',)), None) (10, None, ((10, 10), ('',)), None, None, None, None) 0
# STDOUT: 'x' (0, None, ((0, 1), ('',)), None, None, None, ((0, 1), ('x',))) (1, None, ((1, 1), ('',)), None, None, None, None) 0
# STDOUT: 'xy' (0, None, ((0, 2), ('y',)), None, None, None, ((0, 2), ('xy',))) (2, None, ((2, 2), ('',)), None, None, None, None) 0
# STDOUT: '' (0, None, ((0, 0), ('',)), None, None, None, None) (0, None, ((0, 0), ('',)), None, None, None, None) 0
# STDOUT: 'abc1 zz9' (0, None, ((0, 0), ('',)), ((0, 4), ()), None, None, ((5, 8), ('zz9',))) (8, None, ((8, 8), ('',)), None, None, None, None) 5
# STDOUT: [('Title',), ('Sub *x*',)] ['it', '12', '3', 'tail']
# STDOUT: ['# Title', 'first line', '- item one', '', '## Sub *x*', 'last 12px 3em tail'] ['last 12px 3em tail', '']
