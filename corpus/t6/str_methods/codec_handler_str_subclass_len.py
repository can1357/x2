# tier: 6
# features: codecs, str
# expect: stdout
# An error handler's returned position is checked against the data's real length; a str
# subclass's __len__ is not consulted.
import codecs
class Short(str):
    def __len__(self):
        return 2
def report(e):
    print(type(e).__name__, e.start, e.end, len(e.object), type(e.object).__name__)
    return ('?', 5)
codecs.register_error('smallfix.report', report)
codecs.register_error('smallfix.negative', lambda e: ('?', -1))
codecs.register_error('smallfix.far', lambda e: ('?', 7))
codecs.register_error('smallfix.end', lambda e: ('<%d>' % e.end, len(str(e.object))))
print(Short('abcd\xe9').encode('ascii', 'smallfix.report'))
print(Short('abcd\xe9f').encode('ascii', 'smallfix.report'))
print(Short('\xe9abc').encode('ascii', 'smallfix.negative'))
print(Short('\xe9abc').encode('latin-1', 'smallfix.negative'))
print(Short('\u20acabc').encode('latin-1', 'smallfix.negative'))
print(Short('ab\u20ac').encode('utf-8', 'strict'))
print(Short('ab\udc80cd').encode('utf-8', 'smallfix.end'))
for handler in ('smallfix.far',):
    try:
        print(Short('abcd\xe9').encode('ascii', handler))
    except IndexError as e:
        print('IndexError', e)
try:
    print(Short('\xe9').encode('ascii', 'smallfix.far'))
except IndexError as e:
    print('IndexError', e)
print(b'ab\xffcd'.decode('ascii', 'smallfix.report'))
