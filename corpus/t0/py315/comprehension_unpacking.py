flat = [*row for row in rows]
nested = [*[*cell for cell in row] for row in rows]
filtered = [*row for row in rows if row for col in row]
unique = {*group for group in groups}
merged = {**mapping for mapping in mappings}
combined = {**base for base in bases if base}
lazy_flat = (*row for row in rows)
called = sum(*row for row in rows)
spaced = [ * row for row in rows ]
parenthesized = [*(row) for row in rows]
expression = [*left + right for left, right in pairs]
conditional = (*row if row else () for row in rows)
negated = (*not_row for not_row in rows)
attribute = {**obj.mapping for obj in objects}
wide = {**(first or second) for first, second in pairs}
call_wide = list(*(first if first else second) for first, second in pairs)
lambda_key = {**lambda: x for x in rows}
async def gather(stream):
    a = [*chunk async for chunk in stream]
    b = {*chunk async for chunk in stream}
    c = {**part async for part in stream}
    d = (*chunk async for chunk in stream)
    e = [*await chunk for chunk in stream]
    return a, b, c, d, e
class Holder:
    items = [*row for row in rows]
    table = {**row for row in rows}
def scoped(rows):
    return [*row for row in rows], {**row for row in rows}
