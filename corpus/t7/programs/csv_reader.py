# tier: 7
# features: program, str, generators, state_machine, exceptions
# expect: stdout
def rows(text):
    row, field = [], []
    quoted = after_quote = False
    i = 0
    while i < len(text):
        char = text[i]
        i += 1
        if quoted:
            if char == '"':
                if i < len(text) and text[i] == '"':
                    field.append('"')
                    i += 1
                else:
                    quoted = False
                    after_quote = True
            else:
                field.append(char)
        elif char == ',' or char == '\n':
            row.append(''.join(field))
            field.clear()
            after_quote = False
            if char == '\n':
                yield row
                row = []
        elif after_quote:
            raise ValueError('text after quote')
        elif char == '"':
            if field:
                raise ValueError('quote inside field')
            quoted = True
        else:
            field.append(char)
    if quoted:
        raise ValueError('unclosed quote')
    if row or field or after_quote:
        row.append(''.join(field))
        yield row

def encode(records):
    def field(value):
        value = str(value)
        if any(c in value for c in ',"\n'):
            return '"' + value.replace('"', '""') + '"'
        return value
    return ''.join(','.join(field(value) for value in row) + '\n' for row in records)

records = [['name', 'note', 'count'], ['Ada', 'hello, world', '2'],
           ['é😀', 'say "yes"\nnext line', ''], ['', '', '0']]
text = encode(records)
print('encoded', repr(text))
parsed = list(rows(text))
for record in parsed:
    print(record)
print('roundtrip', parsed == records)
for text in ('', '\n', ',', '""', 'a,b', '"bad', '"a"x', 'a"b'):
    try:
        print(repr(text), list(rows(text)))
    except ValueError as error:
        print(repr(text), type(error).__name__)
