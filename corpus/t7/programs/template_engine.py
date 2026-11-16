# tier: 7
# features: program, str, dict, exceptions
# expect: stdout
def compile_template(text):
    parts = []
    pos = 0
    while pos < len(text):
        start = text.find('{{', pos)
        if start < 0:
            parts.append(('text', text[pos:]))
            break
        parts.append(('text', text[pos:start]))
        end = text.find('}}', start + 2)
        if end < 0:
            raise SyntaxError('unclosed field')
        spec = text[start + 2:end].strip()
        name, separator, fallback = spec.partition('|')
        if not name or any(not segment.isidentifier() for segment in name.split('.')):
            raise SyntaxError('bad field')
        parts.append(('field', (name.split('.'), fallback if separator else None)))
        pos = end + 2
    def render(context):
        result = []
        for kind, value in parts:
            if kind == 'text':
                result.append(value)
                continue
            path, fallback = value
            current = context
            try:
                for key in path:
                    current = current[key]
            except KeyError:
                if fallback is None:
                    raise
                current = fallback
            result.append(str(current))
        return ''.join(result)
    return render

render = compile_template('Hello {{ user.name }}! {{ count }} / {{ missing|n/a }} 😀')
for context in ({'user': {'name': 'Ada'}, 'count': 0},
                {'user': {'name': 'é'}, 'count': False, 'missing': ''}):
    print(render(context))
print('literal', compile_template('plain')({}), repr(compile_template('')({})))
print('adjacent', compile_template('{{x}}{{x}}')({'x': '{{y}}'}))
for text in ('{{', '{{ }}', '{{a..b}}', '{{x}}'):
    try:
        print(compile_template(text)({}))
    except (SyntaxError, KeyError) as error:
        print(repr(text), type(error).__name__)
