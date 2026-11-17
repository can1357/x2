# tier: 6
# features: py315, difflib
# expect: stdout
# difflib.unified_diff accepts color= (off here), and HtmlDiff uses HTML5 markup.
import difflib, inspect
a = ["one\n", "two\n", "three\n"]
b = ["one\n", "2\n", "three\n", "four\n"]
print("".join(difflib.unified_diff(a, b, "a.txt", "b.txt")), end="")
print("".join(difflib.unified_diff(a, b, "a", "b", color=False, n=0)), end="")
print(inspect.signature(difflib.unified_diff))
print(difflib.get_close_matches("appel", ["ape", "apple", "peach", "puppy"]))
print(difflib.get_close_matches("wheel", ["wheel", "while", "shell"], n=2, cutoff=0.6))
s = difflib.SequenceMatcher(None, "abxcd", "abcd")
print(s.ratio(), s.get_matching_blocks(), s.find_longest_match())
html = difflib.HtmlDiff().make_file(["x\n"], ["y\n"])
lines = html.splitlines()
print(lines[0], lines[1].strip())
print([l.strip() for l in lines if "<meta" in l or "<title>" in l])
table = difflib.HtmlDiff().make_table(["same\n", "old\n"], ["same\n", "new\n"])
print(table.count('class="diff_changed"'), table.count("diff_header"))
