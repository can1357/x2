//! Native `array` against CPython 3.14.6: oracle results for every typecode's conversions
//! and overflow messages, construction, indexing, slicing, methods, comparisons, `repr`,
//! pickling, buffer export with resize blocking, file round trips and subclasses.
//!
//! Budget: one Match-driver interpreter, no GC stress.

mod support;

use objects::{Gc, dict, intern};
use vm::{Driver, call, function};

const PROGRAM: &str = r#"import array, warnings, pickle, copy, sys, io
warnings.simplefilter('ignore')
A = array.array
def check(expr, expected):
    got = repr(eval(expr))
    assert got == expected, (expr, got, expected)
def check_raises(expr, kind, message):
    try:
        eval(expr)
    except kind as error:
        assert type(error) is kind and str(error) == message, (expr, type(error), str(error), message)
    else:
        raise AssertionError(expr + ' did not raise')
check_raises("A('b',[128])", OverflowError, 'signed char is greater than maximum')
check_raises("A('b',[-129])", OverflowError, 'signed char is less than minimum')
check_raises("A('B',[-1])", OverflowError, 'unsigned byte integer is less than minimum')
check_raises("A('B',[256])", OverflowError, 'unsigned byte integer is greater than maximum')
check_raises("A('h',[2**15])", OverflowError, 'signed short integer is greater than maximum')
check_raises("A('H',[-1])", OverflowError, 'unsigned short is less than minimum')
check_raises("A('i',[2**31])", OverflowError, 'signed integer is greater than maximum')
check_raises("A('I',[-1])", OverflowError, "can't convert negative value to unsigned int")
check_raises('A(\'I\',[2**32])",          "A(\'l\',[2**63])', SyntaxError, 'invalid syntax (<string>, line 1)')
check_raises("A('L',[-1])", OverflowError, "can't convert negative value to unsigned int")
check_raises("A('q',[2**63])", OverflowError, 'int too big to convert')
check_raises("A('Q',[-1])", OverflowError, "can't convert negative int to unsigned")
check_raises("A('Q',[2**64])", OverflowError, 'int too big to convert')
check_raises("A('b',[1.5])", TypeError, "'float' object cannot be interpreted as an integer")
check_raises("A('f',['x'])", TypeError, 'must be real number, not str')
check("A('d',[1])", "array('d', [1.0])")
check("A('u','abc')", "array('u', 'abc')")
check_raises('A(\'w\',\'abc\')",          "A(\'u\',[\'a\'])', SyntaxError, 'invalid syntax (<string>, line 1)')
check_raises("A('u',[1])", TypeError, 'array item must be a unicode character, not int')
check_raises("A('w',['ab'])", TypeError, 'array item must be a unicode character, not a string of length 2')
check_raises("A('x')", ValueError, 'bad typecode (must be b, B, u, w, h, H, i, I, l, L, q, Q, e, f, d, Zf or Zd)')
check_raises("A('bb')", ValueError, 'bad typecode (must be b, B, u, w, h, H, i, I, l, L, q, Q, e, f, d, Zf or Zd)')
check_raises("A('Z')", ValueError, 'bad typecode (must be b, B, u, w, h, H, i, I, l, L, q, Q, e, f, d, Zf or Zd)')
check_raises("A('')", ValueError, 'bad typecode (must be b, B, u, w, h, H, i, I, l, L, q, Q, e, f, d, Zf or Zd)')
check_raises('A(1)', TypeError, 'array() argument 1 must be str, not int')
check_raises("A('b','abc')", TypeError, "cannot use a str to initialize an array with typecode 'b'")
check_raises("A('u',b'ab')", ValueError, 'bytes length not a multiple of item size')
check("A('b',b'\\\\x01\\\\x02')", "array('b', [92, 120, 48, 49, 92, 120, 48, 50])")
check_raises('A(\'h\',b\'\\\\x01\')",          "A(\'b\',[1,2,3])[1]', SyntaxError, 'invalid syntax (<string>, line 1)')
check_raises("A('b',[1,2,3])[5]", IndexError, 'array index out of range')
check_raises("A('b',[1,2,3])['x']", TypeError, 'array indices must be integers')
check_raises("A('b',[1,2])+A('h',[1])", TypeError, 'bad argument type for built-in operation')
check_raises("A('b',[1])+[1]", TypeError, 'can only append array (not "list") to array')
check("A('b',[1])*3", "array('b', [1, 1, 1])")
check("3*A('b',[1])", "array('b', [1, 1, 1])")
check_raises('A(\'b\')*-1",          "A(\'b\',[1,2])==A(\'h\',[1,2])', SyntaxError, 'invalid syntax (<string>, line 1)')
check("A('b',[1,2])<A('b',[1,3])", 'True')
check("A('f',[1.5])==A('d',[1.5])", 'True')
check_raises('A(\'b\',[1,2])==[1,2]",          "repr(A(\'b\'))', SyntaxError, 'invalid syntax (<string>, line 1)')
check("repr(A('u','ab'))", '"array(\'u\', \'ab\')"')
check("repr(A('d',[1.5]))", '"array(\'d\', [1.5])"')
check("repr(A('w','x'))", '"array(\'w\', \'x\')"')
check_raises('str(A(\'b\',[1]))",          "A(\'b\',[1,2,3]).pop(5)', SyntaxError, 'invalid syntax (<string>, line 1)')
check_raises("A('b').pop()", IndexError, 'pop from empty array')
check_raises("A('b',[1]).remove(5)", ValueError, 'array.remove(x): x not in array')
check_raises("A('b',[1]).index(5)", ValueError, 'array.index(x): x not in array')
check("A('b',[1,2,1]).index(1,1)", '2')
check_raises('A(\'b\',[1,2,1]).count(1)",          "A(\'i\',[1,2]).tobytes()', SyntaxError, 'invalid syntax (<string>, line 1)')
check("A('i',[1]).itemsize", '4')
check("A('d').itemsize", '8')
check("A('u').itemsize", '4')
check("A('w').itemsize", '4')
check_raises('A(\'l\').itemsize",          "A(\'b\',[1,2]).tolist()', SyntaxError, 'invalid syntax (<string>, line 1)')
check("A('u','ab').tounicode()", "'ab'")
check_raises("A('b').tounicode()", ValueError, "tounicode() may only be called on unicode type arrays ('u' or 'w')")
check_raises("A('u').fromunicode(b'x')", TypeError, 'fromunicode() argument must be str, not bytes')
check_raises('A(\'b\').fromunicode(\'x\')",          "A(\'i\').frombytes(b\'abc\')', SyntaxError, 'invalid syntax (<string>, line 1)')
check_raises("A('b').fromlist((1,))", TypeError, 'arg must be list')
check_raises("A('b').fromlist([1,'x'])", TypeError, "'str' object cannot be interpreted as an integer")
check_raises("A('b').extend(A('h'))", TypeError, 'can only extend with array of same kind')
check_raises('A(\'b\').extend([1,2])",          "A(\'h\',[1,256]).byteswap()', SyntaxError, 'invalid syntax (<string>, line 1)')
check("A('b',[1,2,3])[::-1]", "array('b', [3, 2, 1])")
check("A('b',[1,2,3])[1:]", "array('b', [2, 3])")
check("memoryview(A('h',[1,2])).format", "'h'")
check_raises('memoryview(A(\'d\',[1])).itemsize",          "memoryview(A(\'u\',\'a\')).format', SyntaxError, 'invalid syntax (<string>, line 1)')
check("memoryview(A('w','a')).format", "'w'")
check("memoryview(A('l',[1])).format", "'l'")
check("A('b',[1,2,3]).__reduce_ex__(2)", "(<class 'array.array'>, ('b', [1, 2, 3]), None)")
check_raises('A(\'u\',\'ab\').__reduce_ex__(3)",          "A.__class_getitem__(int)', SyntaxError, 'invalid syntax (<string>, line 1)')
check("A('b',range(5))", "array('b', [0, 1, 2, 3, 4])")
check("A('b',iter([1,2]))", "array('b', [1, 2])")
check_raises("A(typecode='b')", TypeError, 'array.array() takes no keyword arguments')
check("A('f',[1e300])", "array('f', [inf])")
check("A('f',[float('nan')])", "array('f', [nan])")
check("A('b',[True])", "array('b', [1])")
check_raises('A(\'d\',[2**1100])",          "A(\'b\',[1,2,3]).insert(10,4)', SyntaxError, 'invalid syntax (<string>, line 1)')
check("A('Q',[2**64-1])", "array('Q', [18446744073709551615])")
check("A('b').__copy__()", "array('b')")
check("A('B',[1]).__deepcopy__({})", "array('B', [1])")
check_raises('A()', TypeError, 'array() takes at least 1 argument (0 given)')
check_raises("A('b',[1],2)", TypeError, 'array() takes at most 2 arguments (3 given)')
check("A('b',A('h',[1,2]))", "array('b', [1, 2])")
check_raises("A('b',A('u','ab'))", TypeError, "cannot use a unicode array to initialize an array with typecode 'b'")
check_raises("A('u',A('b',[1]))", TypeError, 'array item must be a unicode character, not int')
check("A('w',A('u','ab'))", "array('w', 'ab')")
check("A('b',(1,2))", "array('b', [1, 2])")
check_raises("A('b',5)", TypeError, "'int' object is not iterable")
check("type(iter(A('b'))).__name__", "'arrayiterator'")
check("type(iter(A('b'))).__module__", "'array'")
check("list(iter(A('b',[1,2])).__reduce__()[1])", "[array('b', [1, 2])]")
check("A('b',[1,2,3]).index(3,-1)", '2')
check_raises('A(\'b\',[1,2,3]).index(1,1,2)",          "A(\'d\',[float(\'nan\')]).count(float(\'nan\'))', SyntaxError, 'invalid syntax (<string>, line 1)')
check("1 in A('b',[1])", 'True')
check("'a' in A('u','a')", 'True')
check("A('b',[1,2])[-1]", '2')
check_raises("A('b',[1])[-2]", IndexError, 'array index out of range')
check_raises('A(\'b\',[1,2,3,4])[1:4:2]",          "array._array_reconstructor(A,\'b\',1,b\'\\\\x01\')', SyntaxError, 'invalid syntax (<string>, line 1)')
check("array._array_reconstructor(A,'h',3,b'\\\\x00\\\\x01')", "array('H', [23672, 12336, 23672, 12337])")
check_raises("array._array_reconstructor(A,'x',1,b'')", ValueError, 'second argument must be a valid type code')
check_raises('array._array_reconstructor(A,\'b\',99,b\'\')",          "array._array_reconstructor(int,\'b\',1,b\'\')', SyntaxError, 'invalid syntax (<string>, line 1)')
check_raises("array._array_reconstructor(1,'b',1,b'')", TypeError, 'first argument must be a type object, not int')
check_raises("array._array_reconstructor(A,'b',1,'s')", TypeError, 'fourth argument should be bytes, not str')
check_raises('array._array_reconstructor(A,\'i\',1,b\'\\\\x01\\\\x02\\\\x03\')",          "pickle.loads(pickle.dumps(A(\'d\',[1.5,2])))', SyntaxError, 'invalid syntax (<string>, line 1)')
check("copy.deepcopy(A('i',[1]))", "array('i', [1])")
check("A('b',[1]).tobytes()", "b'\\x01'")
check("A('b',[3,1,2]).reverse()", 'None')
check_raises('A(\'b\',[1,2])[True]",          "A(\'i\',[1]).__reduce_ex__(3)', SyntaxError, 'invalid syntax (<string>, line 1)')
check("A('f',[1]).__reduce_ex__(3)[1][2]", '14')
check("A('d',[1]).__reduce_ex__(3)[1][2]", '16')
check("A('q',[1]).__reduce_ex__(3)[1][2]", '12')
check("A('L',[1]).__reduce_ex__(3)[1][2]", '10')
check_raises('A(\'H\',[1]).__reduce_ex__(3)[1][2]",          "A(\'B\',[1]).__reduce_ex__(3)[1][2]', SyntaxError, 'invalid syntax (<string>, line 1)')
check("A('w','a').__reduce_ex__(3)[1][2]", '20')
check("A('b',[1,2]) >= A('b',[1])", 'True')
check("A('b') == A('u')", 'True')
check_raises('A(\'b\',[1]) < A(\'u\',\'a\')",          "A(\'b\',[1])*2.0', SyntaxError, 'invalid syntax (<string>, line 1)')
check_raises("A('b',[1]).__mul__('x')", TypeError, "'str' object cannot be interpreted as an integer")
check_raises("A('b').pop('x')", TypeError, "'str' object cannot be interpreted as an integer")
check_raises("A('b',[1]).insert('x',1)", TypeError, "'str' object cannot be interpreted as an integer")
check_raises("hash(A('b'))", TypeError, "unhashable type: 'array.array'")
check("len(A('i',b'1234'))", '1')
check("A('b',[1,2,3]).__getitem__(slice(None,None,2))", "array('b', [1, 3])")
check("A('u','\\\\U00010000')", "array('u', '\\\\U00010000')")
check("A('b').fromlist([])", 'None')
check_raises('A(\'B\').frombytes(\'x\')",          "A(\'b\').frombytes(memoryview(b\'ab\'))', SyntaxError, 'invalid syntax (<string>, line 1)')
check_raises("A('b').extend(5)", TypeError, "'int' object is not iterable")
check_raises("A('b').extend('ab')", TypeError, "'str' object cannot be interpreted as an integer")
check("A('u').extend('ab')", 'None')
check_raises("A('b').index()", TypeError, 'index expected at least 1 argument, got 0')
check_raises("A('b',[1]).index(1, 0, 'x')", TypeError, 'slice indices must be integers or have an __index__ method')
check("A('b',[0])", "array('b', [0])")
check("A('b',[1])", "array('b', [1])")
check("A('b',[-1])", "array('b', [-1])")
check("A('b',[127])", "array('b', [127])")
check_raises("A('b',[128])", OverflowError, 'signed char is greater than maximum')
check_raises("A('b',[255])", OverflowError, 'signed char is greater than maximum')
check_raises("A('b',[256])", OverflowError, 'signed char is greater than maximum')
check_raises("A('b',[-129])", OverflowError, 'signed char is less than minimum')
check_raises("A('b',[32768])", OverflowError, 'signed short integer is greater than maximum')
check_raises("A('b',[65536])", OverflowError, 'signed short integer is greater than maximum')
check_raises("A('b',[2147483648])", OverflowError, 'signed short integer is greater than maximum')
check_raises("A('b',[4294967296])", OverflowError, 'signed short integer is greater than maximum')
check_raises("A('b',[9223372036854775808])", OverflowError, 'Python int too large to convert to C long')
check_raises("A('b',[18446744073709551616])", OverflowError, 'Python int too large to convert to C long')
check_raises("A('b',[-9223372036854775808])", OverflowError, 'signed short integer is less than minimum')
check_raises("A('b',[1.5])", TypeError, "'float' object cannot be interpreted as an integer")
check("A('B',[0])", "array('B', [0])")
check("A('B',[1])", "array('B', [1])")
check_raises("A('B',[-1])", OverflowError, 'unsigned byte integer is less than minimum')
check("A('B',[127])", "array('B', [127])")
check("A('B',[128])", "array('B', [128])")
check("A('B',[255])", "array('B', [255])")
check_raises("A('B',[256])", OverflowError, 'unsigned byte integer is greater than maximum')
check_raises("A('B',[-129])", OverflowError, 'unsigned byte integer is less than minimum')
check_raises("A('B',[32768])", OverflowError, 'unsigned byte integer is greater than maximum')
check_raises("A('B',[65536])", OverflowError, 'unsigned byte integer is greater than maximum')
check_raises("A('B',[2147483648])", OverflowError, 'unsigned byte integer is greater than maximum')
check_raises("A('B',[4294967296])", OverflowError, 'unsigned byte integer is greater than maximum')
check_raises("A('B',[9223372036854775808])", OverflowError, 'Python int too large to convert to C long')
check_raises("A('B',[18446744073709551616])", OverflowError, 'Python int too large to convert to C long')
check_raises("A('B',[-9223372036854775808])", OverflowError, 'unsigned byte integer is less than minimum')
check_raises("A('B',[1.5])", TypeError, "'float' object cannot be interpreted as an integer")
check("A('h',[0])", "array('h', [0])")
check("A('h',[1])", "array('h', [1])")
check("A('h',[-1])", "array('h', [-1])")
check("A('h',[127])", "array('h', [127])")
check("A('h',[128])", "array('h', [128])")
check("A('h',[255])", "array('h', [255])")
check("A('h',[256])", "array('h', [256])")
check("A('h',[-129])", "array('h', [-129])")
check_raises("A('h',[32768])", OverflowError, 'signed short integer is greater than maximum')
check_raises("A('h',[65536])", OverflowError, 'signed short integer is greater than maximum')
check_raises("A('h',[2147483648])", OverflowError, 'signed short integer is greater than maximum')
check_raises("A('h',[4294967296])", OverflowError, 'signed short integer is greater than maximum')
check_raises("A('h',[9223372036854775808])", OverflowError, 'Python int too large to convert to C long')
check_raises("A('h',[18446744073709551616])", OverflowError, 'Python int too large to convert to C long')
check_raises("A('h',[-9223372036854775808])", OverflowError, 'signed short integer is less than minimum')
check_raises("A('h',[1.5])", TypeError, "'float' object cannot be interpreted as an integer")
check("A('H',[0])", "array('H', [0])")
check("A('H',[1])", "array('H', [1])")
check_raises("A('H',[-1])", OverflowError, 'unsigned short is less than minimum')
check("A('H',[127])", "array('H', [127])")
check("A('H',[128])", "array('H', [128])")
check("A('H',[255])", "array('H', [255])")
check("A('H',[256])", "array('H', [256])")
check_raises("A('H',[-129])", OverflowError, 'unsigned short is less than minimum')
check("A('H',[32768])", "array('H', [32768])")
check_raises("A('H',[65536])", OverflowError, 'unsigned short is greater than maximum')
check_raises("A('H',[2147483648])", OverflowError, 'signed integer is greater than maximum')
check_raises("A('H',[4294967296])", OverflowError, 'signed integer is greater than maximum')
check_raises("A('H',[9223372036854775808])", OverflowError, 'Python int too large to convert to C long')
check_raises("A('H',[18446744073709551616])", OverflowError, 'Python int too large to convert to C long')
check_raises("A('H',[-9223372036854775808])", OverflowError, 'signed integer is less than minimum')
check_raises("A('H',[1.5])", TypeError, "'float' object cannot be interpreted as an integer")
check("A('i',[0])", "array('i', [0])")
check("A('i',[1])", "array('i', [1])")
check("A('i',[-1])", "array('i', [-1])")
check("A('i',[127])", "array('i', [127])")
check("A('i',[128])", "array('i', [128])")
check("A('i',[255])", "array('i', [255])")
check("A('i',[256])", "array('i', [256])")
check("A('i',[-129])", "array('i', [-129])")
check("A('i',[32768])", "array('i', [32768])")
check("A('i',[65536])", "array('i', [65536])")
check_raises("A('i',[2147483648])", OverflowError, 'signed integer is greater than maximum')
check_raises("A('i',[4294967296])", OverflowError, 'signed integer is greater than maximum')
check_raises("A('i',[9223372036854775808])", OverflowError, 'Python int too large to convert to C long')
check_raises("A('i',[18446744073709551616])", OverflowError, 'Python int too large to convert to C long')
check_raises("A('i',[-9223372036854775808])", OverflowError, 'signed integer is less than minimum')
check_raises("A('i',[1.5])", TypeError, "'float' object cannot be interpreted as an integer")
check("A('I',[0])", "array('I', [0])")
check("A('I',[1])", "array('I', [1])")
check_raises("A('I',[-1])", OverflowError, "can't convert negative value to unsigned int")
check("A('I',[127])", "array('I', [127])")
check("A('I',[128])", "array('I', [128])")
check("A('I',[255])", "array('I', [255])")
check("A('I',[256])", "array('I', [256])")
check_raises("A('I',[-129])", OverflowError, "can't convert negative value to unsigned int")
check("A('I',[32768])", "array('I', [32768])")
check("A('I',[65536])", "array('I', [65536])")
check("A('I',[2147483648])", "array('I', [2147483648])")
check_raises("A('I',[4294967296])", OverflowError, 'unsigned int is greater than maximum')
check_raises("A('I',[9223372036854775808])", OverflowError, 'unsigned int is greater than maximum')
check_raises("A('I',[18446744073709551616])", OverflowError, 'Python int too large to convert to C unsigned long')
check_raises("A('I',[-9223372036854775808])", OverflowError, "can't convert negative value to unsigned int")
check_raises("A('I',[1.5])", TypeError, "'float' object cannot be interpreted as an integer")
check("A('l',[0])", "array('l', [0])")
check("A('l',[1])", "array('l', [1])")
check("A('l',[-1])", "array('l', [-1])")
check("A('l',[127])", "array('l', [127])")
check("A('l',[128])", "array('l', [128])")
check("A('l',[255])", "array('l', [255])")
check("A('l',[256])", "array('l', [256])")
check("A('l',[-129])", "array('l', [-129])")
check("A('l',[32768])", "array('l', [32768])")
check("A('l',[65536])", "array('l', [65536])")
check("A('l',[2147483648])", "array('l', [2147483648])")
check("A('l',[4294967296])", "array('l', [4294967296])")
check_raises("A('l',[9223372036854775808])", OverflowError, 'Python int too large to convert to C long')
check_raises("A('l',[18446744073709551616])", OverflowError, 'Python int too large to convert to C long')
check("A('l',[-9223372036854775808])", "array('l', [-9223372036854775808])")
check_raises("A('l',[1.5])", TypeError, "'float' object cannot be interpreted as an integer")
check("A('L',[0])", "array('L', [0])")
check("A('L',[1])", "array('L', [1])")
check_raises("A('L',[-1])", OverflowError, "can't convert negative value to unsigned int")
check("A('L',[127])", "array('L', [127])")
check("A('L',[128])", "array('L', [128])")
check("A('L',[255])", "array('L', [255])")
check("A('L',[256])", "array('L', [256])")
check_raises("A('L',[-129])", OverflowError, "can't convert negative value to unsigned int")
check("A('L',[32768])", "array('L', [32768])")
check("A('L',[65536])", "array('L', [65536])")
check("A('L',[2147483648])", "array('L', [2147483648])")
check("A('L',[4294967296])", "array('L', [4294967296])")
check("A('L',[9223372036854775808])", "array('L', [9223372036854775808])")
check_raises("A('L',[18446744073709551616])", OverflowError, 'Python int too large to convert to C unsigned long')
check_raises("A('L',[-9223372036854775808])", OverflowError, "can't convert negative value to unsigned int")
check_raises("A('L',[1.5])", TypeError, "'float' object cannot be interpreted as an integer")
check("A('q',[0])", "array('q', [0])")
check("A('q',[1])", "array('q', [1])")
check("A('q',[-1])", "array('q', [-1])")
check("A('q',[127])", "array('q', [127])")
check("A('q',[128])", "array('q', [128])")
check("A('q',[255])", "array('q', [255])")
check("A('q',[256])", "array('q', [256])")
check("A('q',[-129])", "array('q', [-129])")
check("A('q',[32768])", "array('q', [32768])")
check("A('q',[65536])", "array('q', [65536])")
check("A('q',[2147483648])", "array('q', [2147483648])")
check("A('q',[4294967296])", "array('q', [4294967296])")
check_raises("A('q',[9223372036854775808])", OverflowError, 'int too big to convert')
check_raises("A('q',[18446744073709551616])", OverflowError, 'int too big to convert')
check("A('q',[-9223372036854775808])", "array('q', [-9223372036854775808])")
check_raises("A('q',[1.5])", TypeError, "'float' object cannot be interpreted as an integer")
check("A('Q',[0])", "array('Q', [0])")
check("A('Q',[1])", "array('Q', [1])")
check_raises("A('Q',[-1])", OverflowError, "can't convert negative int to unsigned")
check("A('Q',[127])", "array('Q', [127])")
check("A('Q',[128])", "array('Q', [128])")
check("A('Q',[255])", "array('Q', [255])")
check("A('Q',[256])", "array('Q', [256])")
check_raises("A('Q',[-129])", OverflowError, "can't convert negative int to unsigned")
check("A('Q',[32768])", "array('Q', [32768])")
check("A('Q',[65536])", "array('Q', [65536])")
check("A('Q',[2147483648])", "array('Q', [2147483648])")
check("A('Q',[4294967296])", "array('Q', [4294967296])")
check("A('Q',[9223372036854775808])", "array('Q', [9223372036854775808])")
check_raises("A('Q',[18446744073709551616])", OverflowError, 'int too big to convert')
check_raises("A('Q',[-9223372036854775808])", OverflowError, "can't convert negative int to unsigned")
check_raises("A('Q',[1.5])", TypeError, "'float' object cannot be interpreted as an integer")
check("A('f',[0])", "array('f', [0.0])")
check("A('f',[1])", "array('f', [1.0])")
check("A('f',[-1])", "array('f', [-1.0])")
check("A('f',[127])", "array('f', [127.0])")
check("A('f',[128])", "array('f', [128.0])")
check("A('f',[255])", "array('f', [255.0])")
check("A('f',[256])", "array('f', [256.0])")
check("A('f',[-129])", "array('f', [-129.0])")
check("A('f',[32768])", "array('f', [32768.0])")
check("A('f',[65536])", "array('f', [65536.0])")
check("A('f',[2147483648])", "array('f', [2147483648.0])")
check("A('f',[4294967296])", "array('f', [4294967296.0])")
check("A('f',[9223372036854775808])", "array('f', [9.223372036854776e+18])")
check("A('f',[18446744073709551616])", "array('f', [1.8446744073709552e+19])")
check("A('f',[-9223372036854775808])", "array('f', [-9.223372036854776e+18])")
check("A('f',[1.5])", "array('f', [1.5])")
check("A('d',[0])", "array('d', [0.0])")
check("A('d',[1])", "array('d', [1.0])")
check("A('d',[-1])", "array('d', [-1.0])")
check("A('d',[127])", "array('d', [127.0])")
check("A('d',[128])", "array('d', [128.0])")
check("A('d',[255])", "array('d', [255.0])")
check("A('d',[256])", "array('d', [256.0])")
check("A('d',[-129])", "array('d', [-129.0])")
check("A('d',[32768])", "array('d', [32768.0])")
check("A('d',[65536])", "array('d', [65536.0])")
check("A('d',[2147483648])", "array('d', [2147483648.0])")
check("A('d',[4294967296])", "array('d', [4294967296.0])")
check("A('d',[9223372036854775808])", "array('d', [9.223372036854776e+18])")
check("A('d',[18446744073709551616])", "array('d', [1.8446744073709552e+19])")
check("A('d',[-9223372036854775808])", "array('d', [-9.223372036854776e+18])")
check("A('d',[1.5])", "array('d', [1.5])")
EXPECTED_RUN = ["array('b', [1, 9, 4, 5])", 'TypeError: can only assign array (not "list") to array slice', "array('b', [7, 9, 7, 5])", 'ValueError: attempt to assign array of size 1 to extended slice of size 2', "array('b', [9, 5])", 'OverflowError: signed char is greater than maximum', "TypeError: 'str' object cannot be interpreted as an integer", 'TypeError: can only extend with array of same kind', "array('b', [9, 5, 9, 5])", 'TypeError: can only extend array with array (not "list")', "array('b', [8, 9, 5, 9, 5])", "array('b', [5, 9, 5, 9, 8])", "array('b', [5, 9, 5, 9, 8])", "array('b', [5, 9, 5, 9])", "array('b', [9, 5, 9])", "array('b', [9, 5, 9, 0, 1, 2])", "array('b', [9, 5, 9, 0, 1, 2, 4])", "array('b')"]
def run(stmts):
    a = A('b', [1, 2, 3, 4, 5])
    out = []
    for stmt in stmts:
        try:
            exec(stmt, {'a': a, 'A': A, 'm': None})
            out.append(repr(a))
        except Exception as error:
            out.append(type(error).__name__ + ': ' + str(error))
    return out
STATEMENTS = ["a[1:3]=A('b',[9])", "a[1:3]=[9]", "a[::2]=A('b',[7,7])", "a[::2]=A('b',[7])", "del a[::2]",
              "a[0]=300", "a[0]='x'", "a+=A('h')", "a*=2", "a+=[1]", "a.insert(-100, 8)", "a.reverse()",
              "a.byteswap()", "a.remove(8)", "a.pop(0)", "a.extend(range(3))", "a.fromlist([4])", "a.clear()"]
assert run(STATEMENTS) == EXPECTED_RUN, run(STATEMENTS)
seed = A('I', [0x12345678, 0xff00ff00, 0])
want = seed.tobytes() * 5
assert (seed * 5).tobytes() == want
seed *= 5
assert seed.tobytes() == want
import sys
try:
    seed *= sys.maxsize
except MemoryError:
    assert seed.tobytes() == want
else:
    raise AssertionError("oversized in-place repeat")
assert not (A('i') * sys.maxsize)
a = A('h', [1, 2])
m = memoryview(a)
assert (m.format, m.itemsize, m.nbytes, m.tolist()) == ('h', 2, 4, [1, 2])
m[0] = 7
assert a[0] == 7
for stmt in ["a.append(1)", "a.pop()", "a *= 2", "a *= 0", "a[0:1] = A('h', [1, 2])", "del a[0]", "a.extend([1])", "a.clear()"]:
    try:
        exec(stmt)
    except BufferError as error:
        assert str(error) == 'cannot resize an array that is exporting buffers'
    else:
        raise AssertionError(stmt)
a *= 1
a[1] = 3
m.release()
a.append(9)
assert a.tolist() == [7, 3, 9]
assert memoryview(A('u', 'a')).format == 'w' and memoryview(A('d', [1.0])).itemsize == 8
assert bytes(A('i', [1, 2])) == b'\x01\x00\x00\x00\x02\x00\x00\x00'
for code in array.typecodes:
    sample = A(code, 'ab' if code in 'uw' else [1, 2])
    for protocol in range(pickle.HIGHEST_PROTOCOL + 1):
        clone = pickle.loads(pickle.dumps(sample, protocol))
        assert clone == sample and clone.typecode == code, (code, protocol)
    assert copy.copy(sample) == sample and copy.deepcopy(sample) == sample
    assert A(code, sample.tobytes()) == sample
    assert list(iter(sample)) == sample.tolist()
buffer = io.BytesIO()
A('i', range(100)).tofile(buffer)
loaded = A('i')
loaded.fromfile(io.BytesIO(buffer.getvalue()), 100)
assert loaded == A('i', range(100))
try:
    A('i').fromfile(io.BytesIO(b'\x00' * 4), 2)
except EOFError as error:
    assert str(error) == "read() didn't return enough bytes"
class S(A):
    pass
s = S('b', [1])
s.x = 1
# Pickling a class needs its module in sys.modules; the harness runs this program as
# `__main__` without registering it there.
import types
main_module = types.ModuleType('__main__')
main_module.__dict__.update(globals())
sys.modules['__main__'] = main_module
assert repr(s) == "S('b', [1])" and s.__reduce_ex__(2) == (S, ('b', [1]), {'x': 1})
assert pickle.loads(pickle.dumps(s)).x == 1
it = iter(A('b', [1, 2, 3]))
next(it)
assert list(pickle.loads(pickle.dumps(it))) == [2, 3]
import struct
assert array.typecodes == ('b', 'B', 'u', 'w', 'h', 'H', 'i', 'I', 'l', 'L', 'q', 'Q', 'e', 'f', 'd', 'Zf', 'Zd') and array.ArrayType is A
assert [A(code).itemsize for code in ('e', 'Zf', 'Zd')] == [2, 8, 16]
half = A('e', [1.5, 2.0, 65504, 65519.99, 1e-8, 5.960464477539063e-08, -0.0, float('inf'), float('nan')])
assert repr(half) == "array('e', [1.5, 2.0, 65504.0, 65504.0, 0.0, 5.960464477539063e-08, -0.0, inf, nan])", repr(half)
assert half.tobytes().hex() == '003e0040ff7bff7b000001000080007c007e', half.tobytes().hex()
assert A('e', [-float('nan')]).tobytes().hex() == '00fe'
# NaN payloads are canonical in x2 (docs/contracts/vectors.md); NaN-ness and sign survive.
import math
assert [(math.isnan(x), math.copysign(1, x)) for x in A('e', bytes.fromhex('307e017c01fe'))] == [(True, 1.0), (True, 1.0), (True, -1.0)]
check_raises("A('e',[65520.0])", OverflowError, 'float too large to pack with e format')
check_raises("A('e',['x'])", TypeError, 'must be real number, not str')
grown = A('e')
check_raises('grown.append(1e10)', OverflowError, 'float too large to pack with e format')
assert len(grown) == 1
grown = A('e', [1.0])
check_raises('grown.insert(0, 1e10)', OverflowError, 'float too large to pack with e format')
assert grown.tolist() == [1.0, 1.0]
grown = A('e', [1.0])
check_raises('grown.fromlist([2.0, 1e10])', OverflowError, 'float too large to pack with e format')
check_raises('grown.__setitem__(0, 1e10)', OverflowError, 'float too large to pack with e format')
assert grown.tolist() == [1.0]
complexes = A('Zf', [1+2j, 3, 4.5])
assert repr(complexes) == "array('Zf', [(1+2j), (3+0j), (4.5+0j)])"
assert complexes.tobytes().hex() == '0000803f0000004000004040000000000000904000000000'
assert repr(A('Zd', [1+2j, -0.0j])) == "array('Zd', [(1+2j), (-0-0j)])"
assert A('Zd', [1+2j, -0.0j]).tobytes().hex() == '000000000000f03f000000000000004000000000000000800000000000000080'
assert repr(A('Zf', [1e40, complex(1e300, 1)])) == "array('Zf', [(inf+0j), (inf+1j)])"
class C:
    def __complex__(self): return 3j
class F:
    def __float__(self): return 2.5
class I:
    def __index__(self): return 7
assert repr(A('Zf', [C(), F(), I(), True])) == "array('Zf', [3j, (2.5+0j), (7+0j), (1+0j)])"
assert repr(A('e', [F(), I(), True])) == "array('e', [2.5, 7.0, 1.0])"
check_raises("A('e',[C()])", TypeError, 'must be real number, not C')
check_raises("A('Zf',['x'])", TypeError, 'must be real number, not str')
check_raises("A('Zf','abc')", TypeError, "cannot use a str to initialize an array with typecode 'Zf'")
check_raises("A('Zf',A('w','x'))", TypeError, "cannot use a unicode array to initialize an array with typecode 'Zf'")
check_raises("A('d',A('Zf',[1,2]))", TypeError, 'must be real number, not complex')
assert repr(A('Zf', A('d', [1, 2]))) == "array('Zf', [(1+0j), (2+0j)])"
swapped = A('Zf', [1+2j]); swapped.byteswap()
assert swapped.tobytes().hex() == '3f80000040000000'
swapped = A('Zd', [1+2j]); swapped.byteswap()
assert swapped.tobytes().hex() == '3ff00000000000004000000000000000'
swapped = A('e', [1.5]); swapped.byteswap()
assert swapped.tobytes().hex() == '3e00'
check_raises("A('Zf',[1j]) < A('Zf',[2j])", TypeError, "'<' not supported between instances of 'complex' and 'complex'")
check_raises("A('Zf',[1j]) < A('d',[1])", TypeError, "'<' not supported between instances of 'complex' and 'float'")
assert A('Zf', [1j]) == A('Zd', [1j]) and A('Zf', [1]) == A('d', [1]) and A('Zf', [1, 2]) != A('Zf', [1, 3])
assert A('Zf', [1]) <= A('Zf', [1, 5j]) and not (A('Zf', [1, 2]) < A('Zf', [1]))
assert A('Zf', [1j, 1j]).count(1j) == 2 and A('Zf', [2, 1j]).index(1j) == 1
check_raises("A('Zf',[1j]) + A('Zd',[1j])", TypeError, 'bad argument type for built-in operation')
assert [memoryview(A(code)).format for code in ('e', 'Zf', 'Zd')] == ['e', 'Zf', 'Zd']
assert A('Zf', [1+2j]).__reduce_ex__(3) == (array._array_reconstructor, (A, 'Zf', 22, b'\x00\x00\x80?\x00\x00\x00@'), None)
assert A('Zd', [1j]).__reduce_ex__(3)[1][2] == 24 and A('e', [1.5]).__reduce_ex__(3)[1][2] == 26
assert A('Zd', [1+2j]).__reduce_ex__(2) == (A, ('Zd', [1+2j]), None)
reconstructed = []
for code in range(22, 28):
    for typecode in ('e', 'Zf', 'Zd', 'd', 'i'):
        data = bytes(range(16))[:{22: 8, 23: 8, 24: 16, 25: 16, 26: 2, 27: 2}[code]]
        try:
            reconstructed.append(repr(array._array_reconstructor(A, typecode, code, data)))
        except (TypeError, OverflowError) as error:
            reconstructed.append(type(error).__name__ + ': ' + str(error))
assert reconstructed == ['TypeError: must be real number, not complex', "array('Zf', [(3.820471434542632e-37+1.0082513512365273e-34j)])", "array('Zd', [(3.820471434542632e-37+1.0082513512365273e-34j)])", 'TypeError: must be real number, not complex', "TypeError: 'complex' object cannot be interpreted as an integer", 'TypeError: must be real number, not complex', "array('Zf', [(9.25571648671185e-41+1.5636842486455404e-36j)])", "array('Zd', [(9.25571648671185e-41+1.5636842486455404e-36j)])", 'TypeError: must be real number, not complex', "TypeError: 'complex' object cannot be interpreted as an integer", 'TypeError: must be real number, not complex', "array('Zf', [0j])", "array('Zd', [(7.949928895127363e-275+3.6919162048650923e-236j)])", 'TypeError: must be real number, not complex', "TypeError: 'complex' object cannot be interpreted as an integer", 'TypeError: must be real number, not complex', "array('Zf', [0j])", "array('Zd', [(1.40159977307889e-309+5.924543410270741e-270j)])", 'TypeError: must be real number, not complex', "TypeError: 'complex' object cannot be interpreted as an integer", "array('e', [1.52587890625e-05])", "array('Zf', [(1.52587890625e-05+0j)])", "array('Zd', [(1.52587890625e-05+0j)])", "array('d', [1.52587890625e-05])", "TypeError: 'float' object cannot be interpreted as an integer", "array('e', [5.960464477539063e-08])", "array('Zf', [(5.960464477539063e-08+0j)])", "array('Zd', [(5.960464477539063e-08+0j)])", "array('d', [5.960464477539063e-08])", "TypeError: 'float' object cannot be interpreted as an integer"], reconstructed
check_raises("array._array_reconstructor(A,'Zf',28,b'')", ValueError, 'third argument must be a valid machine format code.')
check_raises("array._array_reconstructor(A,'Zx',22,b'')", ValueError, 'second argument must be a valid type code')
check_raises("array._array_reconstructor(A,1,22,b'')", TypeError, '_array_reconstructor() argument 2 must be str, not int')
assert array._array_reconstructor.__text_signature__ == '($module, arraytype, typecode, mformat_code, items,\n                     /)'
assert A.__reduce_ex__.__text_signature__ == '($self, value, /)'
assert array.__doc__.startswith('This module defines an object type which can efficiently represent\nan array of basic values: characters, integers, floating-point\nnumbers, complex numbers.')
assert "'Zd'        double complex     16" in A.__doc__
import struct
assert struct.unpack('3d', A('d', [1.0, 2.0, 3.0])) == (1.0, 2.0, 3.0)
"#;

#[test]
fn array_matches_the_oracle_for_every_typecode() {
    let mut interp = support::start(support::config(Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let unit = support::compile(vm, PROGRAM, "<array test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}
