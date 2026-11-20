//! `_locale` against `CPython` 3.14.6 on macOS and 3.15.2 on Linux: `setlocale`,
//! `localeconv`, `nl_langinfo`, `strcoll`, `strxfrm`, `getencoding`, the constants and
//! `locale.Error`.
//!
//! By-design budget: one Match-driver interpreter (the C locale is process-global, so the
//! checks stay in one test). The program switches between `C`, UTF-8, ISO-8859-1 and
//! KOI8-R locales and mixed categories, comparing every result with the oracle's,
//! including decoding of non-UTF-8 `localeconv` and `nl_langinfo` strings. As in `CPython`'s
//! `test_locale`, checks that need a locale the machine lacks are skipped; macOS ships all of
//! them, so none may be missing there.

mod support;

use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn execute(source: &str) {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "_locale", builtins::stdlib::locale::init);
    run(vm, source);
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<locale test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("name key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("module name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let func = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, func, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn locale_matches_cpython() {
    execute(CHECKS);
}

const CHECKS: &str = r#"
import _locale
# LC_CTYPE comes from the environment before any Python code runs, as in CPython.
STARTUP = _locale.setlocale(_locale.LC_CTYPE)
assert STARTUP == _locale.setlocale(_locale.LC_CTYPE, ''), STARTUP
import _locale, locale, sys
results = []
skipped = set()
MISSING = set()
def record(label, thunk, needs=()):
    if MISSING.intersection(needs):
        skipped.add(label)
        return
    try:
        value = thunk()
    except BaseException as e:
        value = '%s: %s' % (type(e).__name__, e)
    results.append((label, repr(value)))
record('names', lambda: sorted(n for n in dir(_locale) if not n.startswith('__')))
record('constants', lambda: sorted((n, getattr(_locale, n)) for n in dir(_locale) if n.isupper()))
record('error', lambda: (_locale.Error.__module__, _locale.Error.__qualname__, _locale.Error.__mro__[1:]))
record('docs', lambda: (_locale.__doc__, _locale.setlocale.__doc__, _locale.strcoll.__text_signature__,
                        _locale.nl_langinfo.__text_signature__, _locale.getencoding.__doc__))
for args in [(99,), (99, 'C'), (_locale.LC_CTYPE, 'xx_YY'), ('a',), (2**40,), (2, 5), (2, 'a\0b'), (),
             (1.5,), (1, 'C', 3)]:
    record('setlocale %r' % (args,), lambda: _locale.setlocale(*args))
record('setlocale kw', lambda: _locale.setlocale(category=1))
# Only the sign of strcoll is defined: glibc's vectorised wcscmp (wcscoll in the C locale)
# returns other magnitudes, such as -4 for ('a', 'b'), when a buffer lies near the end of a
# page, in CPython as in x2, so these rows record the sign.
def sign(order):
    return (order > 0) - (order < 0)
for args in [('a', 'b'), ('b', 'a'), ('a', 'a'), ('a', 1), (1, 'a'), ('a\0', 'b'), ('a',)]:
    record('strcoll %r' % (args,), lambda: sign(_locale.strcoll(*args)))
for arg in ['abc', 'a\0', 1, '', 'Zz']:
    record('strxfrm %r' % (arg,), lambda: _locale.strxfrm(arg))
for key in [1000, 'x', -1, 2**40]:
    record('nl_langinfo %r' % (key,), lambda: _locale.nl_langinfo(key))
LOCALES = ['C', 'en_US.UTF-8', 'de_DE.UTF-8', 'fr_FR.UTF-8', 'ja_JP.UTF-8', 'de_DE.ISO8859-1', 'ru_RU.KOI8-R']
for name in LOCALES:
    try:
        _locale.setlocale(_locale.LC_ALL, name)
    except _locale.Error:
        MISSING.add(name)
assert 'C' not in MISSING and (sys.platform != 'darwin' or not MISSING), MISSING
for name in LOCALES:
    needs = (name,)
    record('set all %s' % name, lambda: _locale.setlocale(_locale.LC_ALL, name), needs)
    record('query all %s' % name, lambda: _locale.setlocale(_locale.LC_ALL), needs)
    record('conv %s' % name, _locale.localeconv, needs)
    record('langinfo %s' % name, lambda: [_locale.nl_langinfo(getattr(_locale, n)) for n in sorted(dir(_locale)) if n.isupper() and not n.startswith('LC_') and n != 'CHAR_MAX'], needs)
    record('encoding %s' % name, _locale.getencoding, needs)
    record('coll %s' % name, lambda: sorted(['b', 'a', '\xc4', 'z', '\xe4', 'B', 'A'], key=_locale.strxfrm), needs)
    record('strcoll %s' % name, lambda: [_locale.strcoll('\xe4', 'z') < 0, _locale.strcoll('a', 'B') < 0], needs)
    record('getlocale %s' % name, lambda: (locale.getlocale(), locale.getlocale(locale.LC_NUMERIC)), needs)
for name in ['de_DE.UTF-8', 'fr_FR.UTF-8']:
    record('mixed %s' % name, lambda: (_locale.setlocale(_locale.LC_ALL, 'en_US.UTF-8'),
                                       _locale.setlocale(_locale.LC_NUMERIC, name),
                                       _locale.setlocale(_locale.LC_MONETARY, name),
                                       _locale.setlocale(_locale.LC_TIME, name),
                                       _locale.localeconv(),
                                       _locale.nl_langinfo(_locale.MON_8),
                                       locale.format_string('%.2f', 1234567.5, grouping=True),
                                       locale.currency(1234.5, grouping=True),
                                       locale.atof(locale.format_string('%.1f', 2.5)),
                                       _locale.setlocale(_locale.LC_ALL)), ('en_US.UTF-8', name))
record('mixed c ctype', lambda: (_locale.setlocale(_locale.LC_ALL, 'C'),
                                 _locale.setlocale(_locale.LC_TIME, 'fr_FR.UTF-8'),
                                 _locale.nl_langinfo(_locale.MON_8),
                                 _locale.setlocale(_locale.LC_MONETARY, 'de_DE.UTF-8'),
                                 _locale.localeconv()['currency_symbol'],
                                 _locale.setlocale(_locale.LC_CTYPE)), ('fr_FR.UTF-8', 'de_DE.UTF-8'))
record('ctype after', lambda: (_locale.setlocale(_locale.LC_ALL, 'en_US.UTF-8'), locale.getlocale(), locale.getencoding(), locale.getpreferredencoding(False)), ('en_US.UTF-8',))
record('normalize', lambda: [locale.normalize(x) for x in ['de', 'en_us', 'C', 'ja_jp.eucjp']])
record('setlocale tuple', lambda: locale.setlocale(locale.LC_ALL, ('de_DE', 'UTF-8')), ('de_DE.UTF-8',))
record('str', lambda: (locale.setlocale(locale.LC_ALL, 'de_DE.UTF-8'), locale.str(3.25), locale.delocalize('1.234,5'), locale.localize('1234.5', grouping=True)), ('de_DE.UTF-8',))
record('restore', lambda: _locale.setlocale(_locale.LC_ALL, 'C'))
EXPECTED_DARWIN = [
    ('names', "['ABDAY_1', 'ABDAY_2', 'ABDAY_3', 'ABDAY_4', 'ABDAY_5', 'ABDAY_6', 'ABDAY_7', 'ABMON_1', 'ABMON_10', 'ABMON_11', 'ABMON_12', 'ABMON_2', 'ABMON_3', 'ABMON_4', 'ABMON_5', 'ABMON_6', 'ABMON_7', 'ABMON_8', 'ABMON_9', 'ALT_DIGITS', 'AM_STR', 'CHAR_MAX', 'CODESET', 'CRNCYSTR', 'DAY_1', 'DAY_2', 'DAY_3', 'DAY_4', 'DAY_5', 'DAY_6', 'DAY_7', 'D_FMT', 'D_T_FMT', 'ERA', 'ERA_D_FMT', 'ERA_D_T_FMT', 'ERA_T_FMT', 'Error', 'LC_ALL', 'LC_COLLATE', 'LC_CTYPE', 'LC_MESSAGES', 'LC_MONETARY', 'LC_NUMERIC', 'LC_TIME', 'MON_1', 'MON_10', 'MON_11', 'MON_12', 'MON_2', 'MON_3', 'MON_4', 'MON_5', 'MON_6', 'MON_7', 'MON_8', 'MON_9', 'NOEXPR', 'PM_STR', 'RADIXCHAR', 'THOUSEP', 'T_FMT', 'T_FMT_AMPM', 'YESEXPR', 'getencoding', 'localeconv', 'nl_langinfo', 'setlocale', 'strcoll', 'strxfrm']"),
    ('constants', "[('ABDAY_1', 14), ('ABDAY_2', 15), ('ABDAY_3', 16), ('ABDAY_4', 17), ('ABDAY_5', 18), ('ABDAY_6', 19), ('ABDAY_7', 20), ('ABMON_1', 33), ('ABMON_10', 42), ('ABMON_11', 43), ('ABMON_12', 44), ('ABMON_2', 34), ('ABMON_3', 35), ('ABMON_4', 36), ('ABMON_5', 37), ('ABMON_6', 38), ('ABMON_7', 39), ('ABMON_8', 40), ('ABMON_9', 41), ('ALT_DIGITS', 49), ('AM_STR', 5), ('CHAR_MAX', 127), ('CODESET', 0), ('CRNCYSTR', 56), ('DAY_1', 7), ('DAY_2', 8), ('DAY_3', 9), ('DAY_4', 10), ('DAY_5', 11), ('DAY_6', 12), ('DAY_7', 13), ('D_FMT', 2), ('D_T_FMT', 1), ('ERA', 45), ('ERA_D_FMT', 46), ('ERA_D_T_FMT', 47), ('ERA_T_FMT', 48), ('LC_ALL', 0), ('LC_COLLATE', 1), ('LC_CTYPE', 2), ('LC_MESSAGES', 6), ('LC_MONETARY', 3), ('LC_NUMERIC', 4), ('LC_TIME', 5), ('MON_1', 21), ('MON_10', 30), ('MON_11', 31), ('MON_12', 32), ('MON_2', 22), ('MON_3', 23), ('MON_4', 24), ('MON_5', 25), ('MON_6', 26), ('MON_7', 27), ('MON_8', 28), ('MON_9', 29), ('NOEXPR', 53), ('PM_STR', 6), ('RADIXCHAR', 50), ('THOUSEP', 51), ('T_FMT', 3), ('T_FMT_AMPM', 4), ('YESEXPR', 52)]"),
    ('error', "('locale', 'Error', (<class 'Exception'>, <class 'BaseException'>, <class 'object'>))"),
    ('docs', "('Support for POSIX locales.', 'Activates/queries locale processing.', '($module, os1, os2, /)', '($module, key, /)', 'Get the current locale encoding.')"),
    ('setlocale (99,)', "'Error: locale query failed'"),
    ("setlocale (99, 'C')", "'Error: unsupported locale setting'"),
    ("setlocale (2, 'xx_YY')", "'Error: unsupported locale setting'"),
    ("setlocale ('a',)", '"TypeError: \'str\' object cannot be interpreted as an integer"'),
    ('setlocale (1099511627776,)', "'OverflowError: Python int too large to convert to C int'"),
    ('setlocale (2, 5)', "'TypeError: setlocale() argument 2 must be str or None, not int'"),
    ("setlocale (2, 'a\\x00b')", "'ValueError: embedded null character'"),
    ('setlocale ()', "'TypeError: setlocale expected at least 1 argument, got 0'"),
    ('setlocale (1.5,)', '"TypeError: \'float\' object cannot be interpreted as an integer"'),
    ("setlocale (1, 'C', 3)", "'TypeError: setlocale expected at most 2 arguments, got 3'"),
    ('setlocale kw', "'TypeError: _locale.setlocale() takes no keyword arguments'"),
    ("strcoll ('a', 'b')", '-1'),
    ("strcoll ('b', 'a')", '1'),
    ("strcoll ('a', 'a')", '0'),
    ("strcoll ('a', 1)", "'TypeError: strcoll() argument 2 must be str, not int'"),
    ("strcoll (1, 'a')", "'TypeError: strcoll() argument 1 must be str, not int'"),
    ("strcoll ('a\\x00', 'b')", "'ValueError: embedded null character'"),
    ("strcoll ('a',)", "'TypeError: strcoll expected 2 arguments, got 1'"),
    ("strxfrm 'abc'", "'abc'"),
    ("strxfrm 'a\\x00'", "'ValueError: embedded null character'"),
    ('strxfrm 1', "'TypeError: strxfrm() argument must be str, not int'"),
    ("strxfrm ''", "''"),
    ("strxfrm 'Zz'", "'Zz'"),
    ('nl_langinfo 1000', "'ValueError: unsupported langinfo constant'"),
    ("nl_langinfo 'x'", '"TypeError: \'str\' object cannot be interpreted as an integer"'),
    ('nl_langinfo -1', "'ValueError: unsupported langinfo constant'"),
    ('nl_langinfo 1099511627776', "'OverflowError: Python int too large to convert to C int'"),
    ('set all C', "'C'"),
    ('query all C', "'C'"),
    ('conv C', "{'int_curr_symbol': '', 'currency_symbol': '', 'mon_decimal_point': '', 'mon_thousands_sep': '', 'mon_grouping': [], 'positive_sign': '', 'negative_sign': '', 'int_frac_digits': 127, 'frac_digits': 127, 'p_cs_precedes': 127, 'p_sep_by_space': 127, 'n_cs_precedes': 127, 'n_sep_by_space': 127, 'p_sign_posn': 127, 'n_sign_posn': 127, 'decimal_point': '.', 'thousands_sep': '', 'grouping': []}"),
    ('langinfo C', "['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat', 'Jan', 'Oct', 'Nov', 'Dec', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', '', 'AM', 'US-ASCII', '', 'Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday', '%m/%d/%y', '%a %b %e %H:%M:%S %Y', '', '', '', '', 'January', 'October', 'November', 'December', 'February', 'March', 'April', 'May', 'June', 'July', 'August', 'September', '^[nN]', 'PM', '.', '', '%H:%M:%S', '%I:%M:%S %p', '^[yY]']"),
    ('encoding C', "'US-ASCII'"),
    ('coll C', "['A', 'B', 'a', 'b', 'z', 'Ä', 'ä']"),
    ('strcoll C', '[False, False]'),
    ('getlocale C', '((None, None), (None, None))'),
    ('set all en_US.UTF-8', "'en_US.UTF-8'"),
    ('query all en_US.UTF-8', "'en_US.UTF-8'"),
    ('conv en_US.UTF-8', "{'int_curr_symbol': 'USD ', 'currency_symbol': '$', 'mon_decimal_point': '.', 'mon_thousands_sep': ',', 'mon_grouping': [3, 0], 'positive_sign': '', 'negative_sign': '-', 'int_frac_digits': 2, 'frac_digits': 2, 'p_cs_precedes': 1, 'p_sep_by_space': 0, 'n_cs_precedes': 1, 'n_sep_by_space': 0, 'p_sign_posn': 1, 'n_sign_posn': 1, 'decimal_point': '.', 'thousands_sep': ',', 'grouping': [3, 0]}"),
    ('langinfo en_US.UTF-8', "['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat', 'Jan', 'Oct', 'Nov', 'Dec', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', '', 'AM', 'UTF-8', '-$', 'Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday', '%m/%d/%Y', '%a %b %e %X %Y', '', '', '', '', 'January', 'October', 'November', 'December', 'February', 'March', 'April', 'May', 'June', 'July', 'August', 'September', '^(([nN]([oO])?)|([nN]))', 'PM', '.', ',', '%H:%M:%S', '%I:%M:%S %p', '^(([yY]([eE][sS])?)|([yY]))']"),
    ('encoding en_US.UTF-8', "'UTF-8'"),
    ('coll en_US.UTF-8', "['a', 'A', 'ä', 'Ä', 'b', 'B', 'z']"),
    ('strcoll en_US.UTF-8', '[True, True]'),
    ('getlocale en_US.UTF-8', "(('en_US', 'UTF-8'), ('en_US', 'UTF-8'))"),
    ('set all de_DE.UTF-8', "'de_DE.UTF-8'"),
    ('query all de_DE.UTF-8', "'de_DE.UTF-8'"),
    ('conv de_DE.UTF-8', "{'int_curr_symbol': 'EUR ', 'currency_symbol': '€', 'mon_decimal_point': ',', 'mon_thousands_sep': '.', 'mon_grouping': [3, 0], 'positive_sign': '', 'negative_sign': '-', 'int_frac_digits': 2, 'frac_digits': 2, 'p_cs_precedes': 0, 'p_sep_by_space': 1, 'n_cs_precedes': 0, 'n_sep_by_space': 1, 'p_sign_posn': 1, 'n_sign_posn': 1, 'decimal_point': ',', 'thousands_sep': '.', 'grouping': [3, 0]}"),
    ('langinfo de_DE.UTF-8', "['So.', 'Mo.', 'Di.', 'Mi.', 'Do.', 'Fr.', 'Sa.', 'Jan.', 'Okt.', 'Nov.', 'Dez.', 'Feb.', 'März', 'Apr.', 'Mai', 'Juni', 'Juli', 'Aug.', 'Sep.', '', 'AM', 'UTF-8', '+€', 'Sonntag', 'Montag', 'Dienstag', 'Mittwoch', 'Donnerstag', 'Freitag', 'Samstag', '%d.%m.%Y', '%a %e %b %X %Y', '', '', '', '', 'Januar', 'Oktober', 'November', 'Dezember', 'Februar', 'März', 'April', 'Mai', 'Juni', 'Juli', 'August', 'September', '^(([nN]([eE][iI][nN])?)|([nN])|([nN]([oO])?)|([nN]))', 'PM', ',', '.', '%H:%M:%S', '%I:%M:%S %p', '^(([jJ]([aA])?)|([jJ])|([yY]([eE][sS])?)|([yY]))']"),
    ('encoding de_DE.UTF-8', "'UTF-8'"),
    ('coll de_DE.UTF-8', "['a', 'A', 'ä', 'Ä', 'b', 'B', 'z']"),
    ('strcoll de_DE.UTF-8', '[True, True]'),
    ('getlocale de_DE.UTF-8', "(('de_DE', 'UTF-8'), ('de_DE', 'UTF-8'))"),
    ('set all fr_FR.UTF-8', "'fr_FR.UTF-8'"),
    ('query all fr_FR.UTF-8', "'fr_FR.UTF-8'"),
    ('conv fr_FR.UTF-8', "{'int_curr_symbol': 'EUR ', 'currency_symbol': '€', 'mon_decimal_point': ',', 'mon_thousands_sep': '\\u202f', 'mon_grouping': [3, 0], 'positive_sign': '', 'negative_sign': '-', 'int_frac_digits': 2, 'frac_digits': 2, 'p_cs_precedes': 0, 'p_sep_by_space': 1, 'n_cs_precedes': 0, 'n_sep_by_space': 1, 'p_sign_posn': 1, 'n_sign_posn': 1, 'decimal_point': ',', 'thousands_sep': '\\u202f', 'grouping': [3, 0]}"),
    ('langinfo fr_FR.UTF-8', "['dim.', 'lun.', 'mar.', 'mer.', 'jeu.', 'ven.', 'sam.', 'janv.', 'oct.', 'nov.', 'déc.', 'févr.', 'mars', 'avr.', 'mai', 'juin', 'juil.', 'août', 'sept.', '', 'AM', 'UTF-8', '+€', 'dimanche', 'lundi', 'mardi', 'mercredi', 'jeudi', 'vendredi', 'samedi', '%d.%m.%Y', '%a %e %b %X %Y', '', '', '', '', 'janvier', 'octobre', 'novembre', 'décembre', 'février', 'mars', 'avril', 'mai', 'juin', 'juillet', 'août', 'septembre', '^(([nN]([oO][nN])?)|([nN])|([nN]([oO])?)|([nN]))', 'PM', ',', '\\u202f', '%H:%M:%S', '%I:%M:%S %p', '^(([oO]([uU][iI])?)|([oO])|([yY]([eE][sS])?)|([yY]))']"),
    ('encoding fr_FR.UTF-8', "'UTF-8'"),
    ('coll fr_FR.UTF-8', "['a', 'A', 'ä', 'Ä', 'b', 'B', 'z']"),
    ('strcoll fr_FR.UTF-8', '[True, True]'),
    ('getlocale fr_FR.UTF-8', "(('fr_FR', 'UTF-8'), ('fr_FR', 'UTF-8'))"),
    ('set all ja_JP.UTF-8', "'ja_JP.UTF-8'"),
    ('query all ja_JP.UTF-8', "'ja_JP.UTF-8'"),
    ('conv ja_JP.UTF-8', "{'int_curr_symbol': 'JPY ', 'currency_symbol': '￥', 'mon_decimal_point': '.', 'mon_thousands_sep': ',', 'mon_grouping': [3, 0], 'positive_sign': '', 'negative_sign': '-', 'int_frac_digits': 0, 'frac_digits': 0, 'p_cs_precedes': 1, 'p_sep_by_space': 0, 'n_cs_precedes': 1, 'n_sep_by_space': 0, 'p_sign_posn': 1, 'n_sign_posn': 1, 'decimal_point': '.', 'thousands_sep': ',', 'grouping': [3, 0]}"),
    ('langinfo ja_JP.UTF-8', "['日', '月', '火', '水', '木', '金', '土', ' 1月', '10月', '11月', '12月', ' 2月', ' 3月', ' 4月', ' 5月', ' 6月', ' 7月', ' 8月', ' 9月', '', '午前', 'UTF-8', '-￥', '日曜日', '月曜日', '火曜日', '水曜日', '木曜日', '金曜日', '土曜日', '%Y/%m/%d', '%a %_m/%e %T %Y', '', '', '', '', '1月', '10月', '11月', '12月', '2月', '3月', '4月', '5月', '6月', '7月', '8月', '9月', '^((いいえ)|([nN])|(いいえ)|([nN]([oO])?)|([nN]))', '午後', '.', ',', '%H時%M分%S秒', '%I:%M:%S %p', '^((はい)|([yY])|(はい)|([yY]([eE][sS])?)|([yY]))']"),
    ('encoding ja_JP.UTF-8', "'UTF-8'"),
    ('coll ja_JP.UTF-8', "['Ä', 'ä', 'a', 'A', 'b', 'B', 'z']"),
    ('strcoll ja_JP.UTF-8', '[True, True]'),
    ('getlocale ja_JP.UTF-8', "(('ja_JP', 'UTF-8'), ('ja_JP', 'UTF-8'))"),
    ('set all de_DE.ISO8859-1', "'de_DE.ISO8859-1'"),
    ('query all de_DE.ISO8859-1', "'de_DE.ISO8859-1'"),
    ('conv de_DE.ISO8859-1', "{'int_curr_symbol': 'EUR ', 'currency_symbol': 'Eu', 'mon_decimal_point': ',', 'mon_thousands_sep': '.', 'mon_grouping': [3, 0], 'positive_sign': '', 'negative_sign': '-', 'int_frac_digits': 2, 'frac_digits': 2, 'p_cs_precedes': 0, 'p_sep_by_space': 1, 'n_cs_precedes': 0, 'n_sep_by_space': 1, 'p_sign_posn': 1, 'n_sign_posn': 1, 'decimal_point': ',', 'thousands_sep': '.', 'grouping': [3, 0]}"),
    ('langinfo de_DE.ISO8859-1', "['So.', 'Mo.', 'Di.', 'Mi.', 'Do.', 'Fr.', 'Sa.', 'Jan.', 'Okt.', 'Nov.', 'Dez.', 'Feb.', 'März', 'Apr.', 'Mai', 'Juni', 'Juli', 'Aug.', 'Sep.', '', 'AM', 'ISO8859-1', '+Eu', 'Sonntag', 'Montag', 'Dienstag', 'Mittwoch', 'Donnerstag', 'Freitag', 'Samstag', '%d.%m.%Y', '%a %e %b %X %Y', '', '', '', '', 'Januar', 'Oktober', 'November', 'Dezember', 'Februar', 'März', 'April', 'Mai', 'Juni', 'Juli', 'August', 'September', '^(([nN]([eE][iI][nN])?)|([nN])|([nN]([oO])?)|([nN]))', 'PM', ',', '.', '%H:%M:%S', '%I:%M:%S %p', '^(([jJ]([aA])?)|([jJ])|([yY]([eE][sS])?)|([yY]))']"),
    ('encoding de_DE.ISO8859-1', "'ISO8859-1'"),
    ('coll de_DE.ISO8859-1', "['a', 'A', 'ä', 'Ä', 'b', 'B', 'z']"),
    ('strcoll de_DE.ISO8859-1', '[True, True]'),
    ('getlocale de_DE.ISO8859-1', "(('de_DE', 'ISO8859-1'), ('de_DE', 'ISO8859-1'))"),
    ('set all ru_RU.KOI8-R', "'ru_RU.KOI8-R'"),
    ('query all ru_RU.KOI8-R', "'ru_RU.KOI8-R'"),
    ('conv ru_RU.KOI8-R', "{'int_curr_symbol': 'RUB ', 'currency_symbol': 'ÒÕÂ', 'mon_decimal_point': ',', 'mon_thousands_sep': '\\x9a', 'mon_grouping': [3, 0], 'positive_sign': '', 'negative_sign': '-', 'int_frac_digits': 2, 'frac_digits': 2, 'p_cs_precedes': 0, 'p_sep_by_space': 1, 'n_cs_precedes': 0, 'n_sep_by_space': 1, 'p_sign_posn': 1, 'n_sign_posn': 1, 'decimal_point': ',', 'thousands_sep': '\\x9a', 'grouping': [3, 0]}"),
    ('langinfo ru_RU.KOI8-R', "['×Ó', 'ÐÎ', '×Ô', 'ÓÒ', 'ÞÔ', 'ÐÔ', 'ÓÂ', 'ÑÎ×.', 'ÏËÔ.', 'ÎÏÑÂ.', 'ÄÅË.', 'ÆÅ×Ò.', 'ÍÁÒÔÁ', 'ÁÐÒ.', 'ÍÁÑ', 'ÉÀÎÑ', 'ÉÀÌÑ', 'Á×Ç.', 'ÓÅÎÔ.', '', 'AM', 'KOI8-R', '+ÒÕÂ', '×ÏÓËÒÅÓÅÎØÅ', 'ÐÏÎÅÄÅÌØÎÉË', '×ÔÏÒÎÉË', 'ÓÒÅÄÁ', 'ÞÅÔ×ÅÒÇ', 'ÐÑÔÎÉÃÁ', 'ÓÕÂÂÏÔÁ', '%d.%m.%Y', '%A, %e %B %Y Ç. %X', '', '', '', '', 'ÑÎ×ÁÒÑ', 'ÏËÔÑÂÒÑ', 'ÎÏÑÂÒÑ', 'ÄÅËÁÂÒÑ', 'ÆÅ×ÒÁÌÑ', 'ÍÁÒÔÁ', 'ÁÐÒÅÌÑ', 'ÍÁÑ', 'ÉÀÎÑ', 'ÉÀÌÑ', 'Á×ÇÕÓÔÁ', 'ÓÅÎÔÑÂÒÑ', '^(([Îî]([Åå][Ôô])?)|([Îî])|([nN]([oO])?)|([nN]))', 'PM', ',', '\\x9a', '%H:%M:%S', '%I:%M:%S %p', '^(([Ää]([Áá])?)|([Ää])|([yY]([eE][sS])?)|([yY]))']"),
    ('encoding ru_RU.KOI8-R', "'KOI8-R'"),
    ('coll ru_RU.KOI8-R', "['a', 'A', 'b', 'B', 'z', 'Ä', 'ä']"),
    ('strcoll ru_RU.KOI8-R', '[False, True]'),
    ('getlocale ru_RU.KOI8-R', "(('ru_RU', 'KOI8-R'), ('ru_RU', 'KOI8-R'))"),
    ('mixed de_DE.UTF-8', "('en_US.UTF-8', 'de_DE.UTF-8', 'de_DE.UTF-8', 'de_DE.UTF-8', {'int_curr_symbol': 'EUR ', 'currency_symbol': '€', 'mon_decimal_point': ',', 'mon_thousands_sep': '.', 'mon_grouping': [3, 0], 'positive_sign': '', 'negative_sign': '-', 'int_frac_digits': 2, 'frac_digits': 2, 'p_cs_precedes': 0, 'p_sep_by_space': 1, 'n_cs_precedes': 0, 'n_sep_by_space': 1, 'p_sign_posn': 1, 'n_sign_posn': 1, 'decimal_point': ',', 'thousands_sep': '.', 'grouping': [3, 0]}, 'August', '1.234.567,50', '1.234,50 €', 2.5, 'en_US.UTF-8/en_US.UTF-8/de_DE.UTF-8/de_DE.UTF-8/de_DE.UTF-8/en_US.UTF-8')"),
    ('mixed fr_FR.UTF-8', "('en_US.UTF-8', 'fr_FR.UTF-8', 'fr_FR.UTF-8', 'fr_FR.UTF-8', {'int_curr_symbol': 'EUR ', 'currency_symbol': '€', 'mon_decimal_point': ',', 'mon_thousands_sep': '\\u202f', 'mon_grouping': [3, 0], 'positive_sign': '', 'negative_sign': '-', 'int_frac_digits': 2, 'frac_digits': 2, 'p_cs_precedes': 0, 'p_sep_by_space': 1, 'n_cs_precedes': 0, 'n_sep_by_space': 1, 'p_sign_posn': 1, 'n_sign_posn': 1, 'decimal_point': ',', 'thousands_sep': '\\u202f', 'grouping': [3, 0]}, 'août', '1\\u202f234\\u202f567,50', '1\\u202f234,50 €', 2.5, 'en_US.UTF-8/en_US.UTF-8/fr_FR.UTF-8/fr_FR.UTF-8/fr_FR.UTF-8/en_US.UTF-8')"),
    ('mixed c ctype', "('C', 'fr_FR.UTF-8', 'août', 'de_DE.UTF-8', '€', 'C')"),
    ('ctype after', "('en_US.UTF-8', ('en_US', 'UTF-8'), 'UTF-8', 'utf-8')"),
    ('normalize', "['de_DE.ISO8859-1', 'en_US.ISO8859-1', 'C', 'ja_JP.eucJP']"),
    ('setlocale tuple', "'de_DE.UTF-8'"),
    ('str', "('de_DE.UTF-8', '3,25', '1234.5', '1.234,5')"),
    ('restore', "'C'"),
]

# CPython 3.15.2 on Linux (glibc: other constants and locale data, gettext).
EXPECTED_LINUX = [
    ('names', "['ABDAY_1', 'ABDAY_2', 'ABDAY_3', 'ABDAY_4', 'ABDAY_5', 'ABDAY_6', 'ABDAY_7', 'ABMON_1', 'ABMON_10', 'ABMON_11', 'ABMON_12', 'ABMON_2', 'ABMON_3', 'ABMON_4', 'ABMON_5', 'ABMON_6', 'ABMON_7', 'ABMON_8', 'ABMON_9', 'ALT_DIGITS', 'AM_STR', 'CHAR_MAX', 'CODESET', 'CRNCYSTR', 'DAY_1', 'DAY_2', 'DAY_3', 'DAY_4', 'DAY_5', 'DAY_6', 'DAY_7', 'D_FMT', 'D_T_FMT', 'ERA', 'ERA_D_FMT', 'ERA_D_T_FMT', 'ERA_T_FMT', 'Error', 'LC_ALL', 'LC_COLLATE', 'LC_CTYPE', 'LC_MESSAGES', 'LC_MONETARY', 'LC_NUMERIC', 'LC_TIME', 'MON_1', 'MON_10', 'MON_11', 'MON_12', 'MON_2', 'MON_3', 'MON_4', 'MON_5', 'MON_6', 'MON_7', 'MON_8', 'MON_9', 'NOEXPR', 'PM_STR', 'RADIXCHAR', 'THOUSEP', 'T_FMT', 'T_FMT_AMPM', 'YESEXPR', '_DATE_FMT', 'bind_textdomain_codeset', 'bindtextdomain', 'dcgettext', 'dgettext', 'getencoding', 'gettext', 'localeconv', 'nl_langinfo', 'setlocale', 'strcoll', 'strxfrm', 'textdomain']"),
    ('constants', "[('ABDAY_1', 131072), ('ABDAY_2', 131073), ('ABDAY_3', 131074), ('ABDAY_4', 131075), ('ABDAY_5', 131076), ('ABDAY_6', 131077), ('ABDAY_7', 131078), ('ABMON_1', 131086), ('ABMON_10', 131095), ('ABMON_11', 131096), ('ABMON_12', 131097), ('ABMON_2', 131087), ('ABMON_3', 131088), ('ABMON_4', 131089), ('ABMON_5', 131090), ('ABMON_6', 131091), ('ABMON_7', 131092), ('ABMON_8', 131093), ('ABMON_9', 131094), ('ALT_DIGITS', 131119), ('AM_STR', 131110), ('CHAR_MAX', 127), ('CODESET', 14), ('CRNCYSTR', 262159), ('DAY_1', 131079), ('DAY_2', 131080), ('DAY_3', 131081), ('DAY_4', 131082), ('DAY_5', 131083), ('DAY_6', 131084), ('DAY_7', 131085), ('D_FMT', 131113), ('D_T_FMT', 131112), ('ERA', 131116), ('ERA_D_FMT', 131118), ('ERA_D_T_FMT', 131120), ('ERA_T_FMT', 131121), ('LC_ALL', 6), ('LC_COLLATE', 3), ('LC_CTYPE', 0), ('LC_MESSAGES', 5), ('LC_MONETARY', 4), ('LC_NUMERIC', 1), ('LC_TIME', 2), ('MON_1', 131098), ('MON_10', 131107), ('MON_11', 131108), ('MON_12', 131109), ('MON_2', 131099), ('MON_3', 131100), ('MON_4', 131101), ('MON_5', 131102), ('MON_6', 131103), ('MON_7', 131104), ('MON_8', 131105), ('MON_9', 131106), ('NOEXPR', 327681), ('PM_STR', 131111), ('RADIXCHAR', 65536), ('THOUSEP', 65537), ('T_FMT', 131114), ('T_FMT_AMPM', 131115), ('YESEXPR', 327680), ('_DATE_FMT', 131180)]"),
    ('error', "('locale', 'Error', (<class 'Exception'>, <class 'BaseException'>, <class 'object'>))"),
    ('docs', "('Support for POSIX locales.', 'Activates/queries locale processing.', '($module, os1, os2, /)', '($module, key, /)', 'Get the current locale encoding.')"),
    ('setlocale (99,)', "'Error: locale query failed'"),
    ("setlocale (99, 'C')", "'Error: unsupported locale setting'"),
    ("setlocale (0, 'xx_YY')", "'Error: unsupported locale setting'"),
    ("setlocale ('a',)", '"TypeError: \'str\' object cannot be interpreted as an integer"'),
    ('setlocale (1099511627776,)', "'OverflowError: Python int too large to convert to C int'"),
    ('setlocale (2, 5)', "'TypeError: setlocale() argument 2 must be str or None, not int'"),
    ("setlocale (2, 'a\\x00b')", "'ValueError: embedded null character'"),
    ('setlocale ()', "'TypeError: setlocale expected at least 1 argument, got 0'"),
    ('setlocale (1.5,)', '"TypeError: \'float\' object cannot be interpreted as an integer"'),
    ("setlocale (1, 'C', 3)", "'TypeError: setlocale expected at most 2 arguments, got 3'"),
    ('setlocale kw', "'TypeError: _locale.setlocale() takes no keyword arguments'"),
    ("strcoll ('a', 'b')", '-1'),
    ("strcoll ('b', 'a')", '1'),
    ("strcoll ('a', 'a')", '0'),
    ("strcoll ('a', 1)", "'TypeError: strcoll() argument 2 must be str, not int'"),
    ("strcoll (1, 'a')", "'TypeError: strcoll() argument 1 must be str, not int'"),
    ("strcoll ('a\\x00', 'b')", "'ValueError: embedded null character'"),
    ("strcoll ('a',)", "'TypeError: strcoll expected 2 arguments, got 1'"),
    ("strxfrm 'abc'", "'abc'"),
    ("strxfrm 'a\\x00'", "'ValueError: embedded null character'"),
    ('strxfrm 1', "'TypeError: strxfrm() argument must be str, not int'"),
    ("strxfrm ''", "''"),
    ("strxfrm 'Zz'", "'Zz'"),
    ('nl_langinfo 1000', "'ValueError: unsupported langinfo constant'"),
    ("nl_langinfo 'x'", '"TypeError: \'str\' object cannot be interpreted as an integer"'),
    ('nl_langinfo -1', "'ValueError: unsupported langinfo constant'"),
    ('nl_langinfo 1099511627776', "'OverflowError: Python int too large to convert to C int'"),
    ('set all C', "'C'"),
    ('query all C', "'C'"),
    ('conv C', "{'int_curr_symbol': '', 'currency_symbol': '', 'mon_decimal_point': '', 'mon_thousands_sep': '', 'mon_grouping': [], 'positive_sign': '', 'negative_sign': '', 'int_frac_digits': 127, 'frac_digits': 127, 'p_cs_precedes': 127, 'p_sep_by_space': 127, 'n_cs_precedes': 127, 'n_sep_by_space': 127, 'p_sign_posn': 127, 'n_sign_posn': 127, 'decimal_point': '.', 'thousands_sep': '', 'grouping': []}"),
    ('langinfo C', "['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat', 'Jan', 'Oct', 'Nov', 'Dec', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', '', 'AM', 'ANSI_X3.4-1968', '-', 'Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday', '%m/%d/%y', '%a %b %e %H:%M:%S %Y', '', '', '', '', 'January', 'October', 'November', 'December', 'February', 'March', 'April', 'May', 'June', 'July', 'August', 'September', '^[nN]', 'PM', '.', '', '%H:%M:%S', '%I:%M:%S %p', '^[yY]', '%a %b %e %H:%M:%S %Z %Y']"),
    ('encoding C', "'ANSI_X3.4-1968'"),
    ('coll C', "['A', 'B', 'a', 'b', 'z', 'Ä', 'ä']"),
    ('strcoll C', '[False, False]'),
    ('getlocale C', '((None, None), (None, None))'),
    ('set all en_US.UTF-8', "'en_US.UTF-8'"),
    ('query all en_US.UTF-8', "'en_US.UTF-8'"),
    ('conv en_US.UTF-8', "{'int_curr_symbol': 'USD ', 'currency_symbol': '$', 'mon_decimal_point': '.', 'mon_thousands_sep': ',', 'mon_grouping': [3, 0], 'positive_sign': '', 'negative_sign': '-', 'int_frac_digits': 2, 'frac_digits': 2, 'p_cs_precedes': 1, 'p_sep_by_space': 0, 'n_cs_precedes': 1, 'n_sep_by_space': 0, 'p_sign_posn': 1, 'n_sign_posn': 1, 'decimal_point': '.', 'thousands_sep': ',', 'grouping': [3, 0]}"),
    ('langinfo en_US.UTF-8', "['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat', 'Jan', 'Oct', 'Nov', 'Dec', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', '', 'AM', 'UTF-8', '-$', 'Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday', '%m/%d/%Y', '%a %d %b %Y %r %Z', '', '', '', '', 'January', 'October', 'November', 'December', 'February', 'March', 'April', 'May', 'June', 'July', 'August', 'September', '^[-0nN]', 'PM', '.', ',', '%r', '%I:%M:%S %p', '^[+1yY]', '%a %b %e %r %Z %Y']"),
    ('encoding en_US.UTF-8', "'UTF-8'"),
    ('coll en_US.UTF-8', "['a', 'A', 'ä', 'Ä', 'b', 'B', 'z']"),
    ('strcoll en_US.UTF-8', '[True, True]'),
    ('getlocale en_US.UTF-8', "(('en_US', 'UTF-8'), ('en_US', 'UTF-8'))"),
    ('set all de_DE.UTF-8', "'de_DE.UTF-8'"),
    ('query all de_DE.UTF-8', "'de_DE.UTF-8'"),
    ('conv de_DE.UTF-8', "{'int_curr_symbol': 'EUR ', 'currency_symbol': '€', 'mon_decimal_point': ',', 'mon_thousands_sep': '.', 'mon_grouping': [3, 0], 'positive_sign': '', 'negative_sign': '-', 'int_frac_digits': 2, 'frac_digits': 2, 'p_cs_precedes': 0, 'p_sep_by_space': 1, 'n_cs_precedes': 0, 'n_sep_by_space': 1, 'p_sign_posn': 1, 'n_sign_posn': 1, 'decimal_point': ',', 'thousands_sep': '.', 'grouping': [3, 0]}"),
    ('langinfo de_DE.UTF-8', "['So', 'Mo', 'Di', 'Mi', 'Do', 'Fr', 'Sa', 'Jan', 'Okt', 'Nov', 'Dez', 'Feb', 'Mär', 'Apr', 'Mai', 'Jun', 'Jul', 'Aug', 'Sep', '', '', 'UTF-8', '+€', 'Sonntag', 'Montag', 'Dienstag', 'Mittwoch', 'Donnerstag', 'Freitag', 'Samstag', '%d.%m.%Y', '%a %d %b %Y %T %Z', '', '', '', '', 'Januar', 'Oktober', 'November', 'Dezember', 'Februar', 'März', 'April', 'Mai', 'Juni', 'Juli', 'August', 'September', '^[-0nN]', '', ',', '.', '%T', '', '^[+1jJyY]', '%a %-d. %b %H:%M:%S %Z %Y']"),
    ('encoding de_DE.UTF-8', "'UTF-8'"),
    ('coll de_DE.UTF-8', "['a', 'A', 'ä', 'Ä', 'b', 'B', 'z']"),
    ('strcoll de_DE.UTF-8', '[True, True]'),
    ('getlocale de_DE.UTF-8', "(('de_DE', 'UTF-8'), ('de_DE', 'UTF-8'))"),
    ('set all fr_FR.UTF-8', "'fr_FR.UTF-8'"),
    ('query all fr_FR.UTF-8', "'fr_FR.UTF-8'"),
    ('conv fr_FR.UTF-8', "{'int_curr_symbol': 'EUR ', 'currency_symbol': '€', 'mon_decimal_point': ',', 'mon_thousands_sep': '\\u202f', 'mon_grouping': [3, 0], 'positive_sign': '', 'negative_sign': '-', 'int_frac_digits': 2, 'frac_digits': 2, 'p_cs_precedes': 0, 'p_sep_by_space': 1, 'n_cs_precedes': 0, 'n_sep_by_space': 1, 'p_sign_posn': 1, 'n_sign_posn': 1, 'decimal_point': ',', 'thousands_sep': '\\u202f', 'grouping': [3, 0]}"),
    ('langinfo fr_FR.UTF-8', "['dim.', 'lun.', 'mar.', 'mer.', 'jeu.', 'ven.', 'sam.', 'janv.', 'oct.', 'nov.', 'déc.', 'févr.', 'mars', 'avril', 'mai', 'juin', 'juil.', 'août', 'sept.', '', '', 'UTF-8', '+€', 'dimanche', 'lundi', 'mardi', 'mercredi', 'jeudi', 'vendredi', 'samedi', '%d/%m/%Y', '%a %d %b %Y %T', '', '', '', '', 'janvier', 'octobre', 'novembre', 'décembre', 'février', 'mars', 'avril', 'mai', 'juin', 'juillet', 'août', 'septembre', '^[-0nN]', '', ',', '\\u202f', '%T', '', '^[+1oOyY]', '%a %d %b %Y %T %Z']"),
    ('encoding fr_FR.UTF-8', "'UTF-8'"),
    ('coll fr_FR.UTF-8', "['a', 'A', 'ä', 'Ä', 'b', 'B', 'z']"),
    ('strcoll fr_FR.UTF-8', '[True, True]'),
    ('getlocale fr_FR.UTF-8', "(('fr_FR', 'UTF-8'), ('fr_FR', 'UTF-8'))"),
    ('set all ja_JP.UTF-8', "'ja_JP.UTF-8'"),
    ('query all ja_JP.UTF-8', "'ja_JP.UTF-8'"),
    ('conv ja_JP.UTF-8', "{'int_curr_symbol': 'JPY ', 'currency_symbol': '￥', 'mon_decimal_point': '.', 'mon_thousands_sep': ',', 'mon_grouping': [3, 0], 'positive_sign': '', 'negative_sign': '-', 'int_frac_digits': 0, 'frac_digits': 0, 'p_cs_precedes': 1, 'p_sep_by_space': 0, 'n_cs_precedes': 1, 'n_sep_by_space': 0, 'p_sign_posn': 4, 'n_sign_posn': 4, 'decimal_point': '.', 'thousands_sep': ',', 'grouping': [3, 0]}"),
    ('langinfo ja_JP.UTF-8', "['日', '月', '火', '水', '木', '金', '土', ' 1月', '10月', '11月', '12月', ' 2月', ' 3月', ' 4月', ' 5月', ' 6月', ' 7月', ' 8月', ' 9月', '〇;一;二;三;四;五;六;七;八;九;十;十一;十二;十三;十四;十五;十六;十七;十八;十九;二十;二十一;二十二;二十三;二十四;二十五;二十六;二十七;二十八;二十九;三十;三十一;三十二;三十三;三十四;三十五;三十六;三十七;三十八;三十九;四十;四十一;四十二;四十三;四十四;四十五;四十六;四十七;四十八;四十九;五十;五十一;五十二;五十三;五十四;五十五;五十六;五十七;五十八;五十九;六十;六十一;六十二;六十三;六十四;六十五;六十六;六十七;六十八;六十九;七十;七十一;七十二;七十三;七十四;七十五;七十六;七十七;七十八;七十九;八十;八十一;八十二;八十三;八十四;八十五;八十六;八十七;八十八;八十九;九十;九十一;九十二;九十三;九十四;九十五;九十六;九十七;九十八;九十九', '午前', 'UTF-8', '-￥', '日曜日', '月曜日', '火曜日', '水曜日', '木曜日', '金曜日', '土曜日', '%Y年%m月%d日', '%Y年%m月%d日 %H時%M分%S秒', '+:2:2020/01/01:+*:令和:%EC%Ey年;+:1:2019/05/01:2019/12/31:令和:%EC元年;+:2:1990/01/01:2019/04/30:平成:%EC%Ey年;+:1:1989/01/08:1989/12/31:平成:%EC元年;+:2:1927/01/01:1989/01/07:昭和:%EC%Ey年;+:1:1926/12/25:1926/12/31:昭和:%EC元年;+:2:1913/01/01:1926/12/24:大正:%EC%Ey年;+:1:1912/07/30:1912/12/31:大正:%EC元年;+:6:1873/01/01:1912/07/29:明治:%EC%Ey年;+:1:0001/01/01:1872/12/31:西暦:%EC%Ey年;+:1:-0001/12/31:-*:紀元前:%EC%Ey年', '%EY%m月%d日', '%EY%m月%d日 %H時%M分%S秒', '', '1月', '10月', '11月', '12月', '2月', '3月', '4月', '5月', '6月', '7月', '8月', '9月', '^([-0nNｎＮ]|いいえ|イイエ)', '午後', '.', ',', '%H時%M分%S秒', '%p%I時%M分%S秒', '^([+1yYｙＹ]|はい|ハイ)', '%Y年 %b %e日 %A %H:%M:%S %Z']"),
    ('encoding ja_JP.UTF-8', "'UTF-8'"),
    ('coll ja_JP.UTF-8', "['A', 'B', 'a', 'b', 'z', 'Ä', 'ä']"),
    ('strcoll ja_JP.UTF-8', '[False, False]'),
    ('getlocale ja_JP.UTF-8', "(('ja_JP', 'UTF-8'), ('ja_JP', 'UTF-8'))"),
    ('set all de_DE.ISO8859-1', "'de_DE.ISO8859-1'"),
    ('query all de_DE.ISO8859-1', "'de_DE.ISO8859-1'"),
    ('conv de_DE.ISO8859-1', "{'int_curr_symbol': 'EUR ', 'currency_symbol': 'EUR', 'mon_decimal_point': ',', 'mon_thousands_sep': '.', 'mon_grouping': [3, 0], 'positive_sign': '', 'negative_sign': '-', 'int_frac_digits': 2, 'frac_digits': 2, 'p_cs_precedes': 0, 'p_sep_by_space': 1, 'n_cs_precedes': 0, 'n_sep_by_space': 1, 'p_sign_posn': 1, 'n_sign_posn': 1, 'decimal_point': ',', 'thousands_sep': '.', 'grouping': [3, 0]}"),
    ('langinfo de_DE.ISO8859-1', "['So', 'Mo', 'Di', 'Mi', 'Do', 'Fr', 'Sa', 'Jan', 'Okt', 'Nov', 'Dez', 'Feb', 'Mär', 'Apr', 'Mai', 'Jun', 'Jul', 'Aug', 'Sep', '', '', 'ISO-8859-1', '+EUR', 'Sonntag', 'Montag', 'Dienstag', 'Mittwoch', 'Donnerstag', 'Freitag', 'Samstag', '%d.%m.%Y', '%a %d %b %Y %T %Z', '', '', '', '', 'Januar', 'Oktober', 'November', 'Dezember', 'Februar', 'März', 'April', 'Mai', 'Juni', 'Juli', 'August', 'September', '^[-0nN]', '', ',', '.', '%T', '', '^[+1jJyY]', '%a %-d. %b %H:%M:%S %Z %Y']"),
    ('encoding de_DE.ISO8859-1', "'ISO-8859-1'"),
    ('coll de_DE.ISO8859-1', "['a', 'A', 'ä', 'Ä', 'b', 'B', 'z']"),
    ('strcoll de_DE.ISO8859-1', '[True, True]'),
    ('getlocale de_DE.ISO8859-1', "(('de_DE', 'ISO8859-1'), ('de_DE', 'ISO8859-1'))"),
    ('set all ru_RU.KOI8-R', "'ru_RU.KOI8-R'"),
    ('query all ru_RU.KOI8-R', "'ru_RU.KOI8-R'"),
    ('conv ru_RU.KOI8-R', "{'int_curr_symbol': 'RUB ', 'currency_symbol': 'руб', 'mon_decimal_point': ',', 'mon_thousands_sep': '\\xa0', 'mon_grouping': [3, 0], 'positive_sign': '', 'negative_sign': '-', 'int_frac_digits': 2, 'frac_digits': 2, 'p_cs_precedes': 0, 'p_sep_by_space': 1, 'n_cs_precedes': 0, 'n_sep_by_space': 1, 'p_sign_posn': 1, 'n_sign_posn': 1, 'decimal_point': ',', 'thousands_sep': '\\xa0', 'grouping': [3, 0]}"),
    ('langinfo ru_RU.KOI8-R', "['Вс', 'Пн', 'Вт', 'Ср', 'Чт', 'Пт', 'Сб', 'янв', 'окт', 'ноя', 'дек', 'фев', 'мар', 'апр', 'мая', 'июн', 'июл', 'авг', 'сен', '', '', 'KOI8-R', '+руб', 'Воскресенье', 'Понедельник', 'Вторник', 'Среда', 'Четверг', 'Пятница', 'Суббота', '%d.%m.%Y', '%a %d %b %Y %T', '', '', '', '', 'января', 'октября', 'ноября', 'декабря', 'февраля', 'марта', 'апреля', 'мая', 'июня', 'июля', 'августа', 'сентября', '^[-0nNНн]', '', ',', '\\xa0', '%T', '', '^[+1yYДд]', '%a %d %b %Y %T %Z']"),
    ('encoding ru_RU.KOI8-R', "'KOI8-R'"),
    ('coll ru_RU.KOI8-R', "['Ä', 'ä', 'a', 'A', 'b', 'B', 'z']"),
    ('strcoll ru_RU.KOI8-R', '[True, True]'),
    ('getlocale ru_RU.KOI8-R', "(('ru_RU', 'KOI8-R'), ('ru_RU', 'KOI8-R'))"),
    ('mixed de_DE.UTF-8', "('en_US.UTF-8', 'de_DE.UTF-8', 'de_DE.UTF-8', 'de_DE.UTF-8', {'int_curr_symbol': 'EUR ', 'currency_symbol': '€', 'mon_decimal_point': ',', 'mon_thousands_sep': '.', 'mon_grouping': [3, 0], 'positive_sign': '', 'negative_sign': '-', 'int_frac_digits': 2, 'frac_digits': 2, 'p_cs_precedes': 0, 'p_sep_by_space': 1, 'n_cs_precedes': 0, 'n_sep_by_space': 1, 'p_sign_posn': 1, 'n_sign_posn': 1, 'decimal_point': ',', 'thousands_sep': '.', 'grouping': [3, 0]}, 'August', '1.234.567,50', '1.234,50 €', 2.5, 'LC_CTYPE=en_US.UTF-8;LC_NUMERIC=de_DE.UTF-8;LC_TIME=de_DE.UTF-8;LC_COLLATE=en_US.UTF-8;LC_MONETARY=de_DE.UTF-8;LC_MESSAGES=en_US.UTF-8;LC_PAPER=en_US.UTF-8;LC_NAME=en_US.UTF-8;LC_ADDRESS=en_US.UTF-8;LC_TELEPHONE=en_US.UTF-8;LC_MEASUREMENT=en_US.UTF-8;LC_IDENTIFICATION=en_US.UTF-8')"),
    ('mixed fr_FR.UTF-8', "('en_US.UTF-8', 'fr_FR.UTF-8', 'fr_FR.UTF-8', 'fr_FR.UTF-8', {'int_curr_symbol': 'EUR ', 'currency_symbol': '€', 'mon_decimal_point': ',', 'mon_thousands_sep': '\\u202f', 'mon_grouping': [3, 0], 'positive_sign': '', 'negative_sign': '-', 'int_frac_digits': 2, 'frac_digits': 2, 'p_cs_precedes': 0, 'p_sep_by_space': 1, 'n_cs_precedes': 0, 'n_sep_by_space': 1, 'p_sign_posn': 1, 'n_sign_posn': 1, 'decimal_point': ',', 'thousands_sep': '\\u202f', 'grouping': [3, 0]}, 'août', '1\\u202f234\\u202f567,50', '1\\u202f234,50 €', 2.5, 'LC_CTYPE=en_US.UTF-8;LC_NUMERIC=fr_FR.UTF-8;LC_TIME=fr_FR.UTF-8;LC_COLLATE=en_US.UTF-8;LC_MONETARY=fr_FR.UTF-8;LC_MESSAGES=en_US.UTF-8;LC_PAPER=en_US.UTF-8;LC_NAME=en_US.UTF-8;LC_ADDRESS=en_US.UTF-8;LC_TELEPHONE=en_US.UTF-8;LC_MEASUREMENT=en_US.UTF-8;LC_IDENTIFICATION=en_US.UTF-8')"),
    ('mixed c ctype', "('C', 'fr_FR.UTF-8', 'août', 'de_DE.UTF-8', '€', 'C')"),
    ('ctype after', "('en_US.UTF-8', ('en_US', 'UTF-8'), 'UTF-8', 'utf-8')"),
    ('normalize', "['de_DE.ISO8859-1', 'en_US.ISO8859-1', 'C', 'ja_JP.eucJP']"),
    ('setlocale tuple', "'de_DE.UTF-8'"),
    ('str', "('de_DE.UTF-8', '3,25', '1234.5', '1.234,5')"),
    ('restore', "'C'"),
]
EXPECTED = {'darwin': EXPECTED_DARWIN, 'linux': EXPECTED_LINUX}[sys.platform]
EXPECTED = [(label, value) for label, value in EXPECTED if label not in skipped]

assert [label for label, _ in results] == [label for label, _ in EXPECTED], [label for label, _ in results]
mismatches = [(label, actual, expected) for (label, actual), (_, expected) in zip(results, EXPECTED)
              if actual != expected]
for mismatch in mismatches[:20]:
    print(mismatch)
assert not mismatches, '%d mismatches, first: %r' % (len(mismatches), mismatches[0])
"#;
