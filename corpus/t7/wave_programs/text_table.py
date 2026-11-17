# tier: 7
# features: programs, formatting, strings
# expect: stdout
"""A text table formatter with alignment, wrapping and numeric formatting."""


class Column:
    def __init__(self, title, align="<", width=None, fmt=None):
        if align not in "<>^":
            raise ValueError(f"bad alignment {align!r}")
        self.title = title
        self.align = align
        self.width = width
        self.fmt = fmt

    def render(self, value):
        if value is None:
            return "-"
        if self.fmt:
            return format(value, self.fmt)
        return str(value)


def wrap(text, width):
    words = text.split()
    lines, current = [], ""
    for word in words:
        while len(word) > width:
            if current:
                lines.append(current)
                current = ""
            lines.append(word[:width])
            word = word[width:]
        candidate = f"{current} {word}" if current else word
        if len(candidate) <= width:
            current = candidate
        else:
            lines.append(current)
            current = word
    if current or not lines:
        lines.append(current)
    return lines


class Table:
    def __init__(self, *columns):
        self.columns = columns
        self.rows = []

    def add(self, *values):
        if len(values) != len(self.columns):
            raise ValueError(f"expected {len(self.columns)} values, got {len(values)}")
        self.rows.append([col.render(v) for col, v in zip(self.columns, values)])

    def widths(self):
        result = []
        for i, col in enumerate(self.columns):
            natural = max([len(col.title)] + [len(row[i]) for row in self.rows])
            result.append(min(natural, col.width) if col.width else natural)
        return result

    def render(self):
        widths = self.widths()
        border = "+" + "+".join("-" * (w + 2) for w in widths) + "+"
        out = [border]
        out.append("|" + "|".join(f" {c.title:^{w}} " for c, w in zip(self.columns, widths)) + "|")
        out.append(border.replace("-", "="))
        for row in self.rows:
            cells = [wrap(text, w) for text, w in zip(row, widths)]
            height = max(len(c) for c in cells)
            for line_no in range(height):
                parts = []
                for col, cell, w in zip(self.columns, cells, widths):
                    text = cell[line_no] if line_no < len(cell) else ""
                    parts.append(f" {text:{col.align}{w}} ")
                out.append("|" + "|".join(parts) + "|")
        out.append(border)
        return "\n".join(out)


table = Table(Column("Item"), Column("Qty", ">", fmt="d"), Column("Price", ">", fmt=",.2f"),
              Column("Notes", "<", width=18), Column("Ok", "^"))
table.add("apple", 3, 1234.5, "fresh from the orchard this morning", True)
table.add("banana", 12, 0.25, None, False)
table.add("cherry-tomato-extra-long", 0, 1e6, "supercalifragilisticexpialidocious word", None)
table.add("", -5, -0.004, "", "")
print(table.render())
for bad in [lambda: table.add(1), lambda: Column("x", "|"), lambda: Table(Column("n", fmt="d")).add("str")]:
    try:
        bad()
    except ValueError as error:
        print("ValueError:", error)
print(wrap("", 5), wrap("a b c d e f", 3), wrap("abcdefghij", 4))


def from_records(records, columns):
    table = Table(*columns)
    for record in records:
        table.add(*(record.get(col.title.lower()) for col in columns))
    return table


records = [{"name": "x", "score": 9.5}, {"name": "longer name here", "score": None}, {"score": 100}]
report = from_records(records, [Column("Name", "^", width=8), Column("Score", ">", fmt=".1f")])
print(report.render())
print(Table(Column("Empty")).render())
