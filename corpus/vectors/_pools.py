"""Stable input pools for text and byte operations; never salted or unordered."""


TEXT = (
    "", "a", "A", "ab", "aba", "abc abc", "aaabaaa", " \t\n", " a b ", "a\tb\tc",
    "a\nb\r\nc\rd", "\v\f\x1c\x1d\x1e\x85\u2028\u2029", "a\x00b", "'\"\\",
    "Straße", "ß", "İıiI", "Σσς", "ǳǲǱ", "ﬃ", "é", "e\u0301", "\u0301a",
    "你好世界", "ＡＢＣ１２３", "١٢٣", "²³", "¼Ⅷ", "-123", "+123", "00123",
    "foo_bar", "class", "9name", "a\u200db", "\u200b", "\u00a0\u2003", "\ufeff",
    "🦀🐍😀", "a😀b", "𐐀𐐨", "𝟘𝟙", "\U0010ffff", "\x7f\x80\x1b", "one\n\n",
    "a--b--", "Ångström", "ǅuro", "a\r\nb\n", "x" * 40,
)

BINARY = (
    b"", b"a", b"A", b"ab", b"aba", b"abc abc", b"aaabaaa", b" \t\n", b" a b ",
    b"a\tb\tc", b"a\nb\r\nc\rd", b"\v\f\x1c\x1d\x1e\x85", b"a\x00b", b"'\"\\",
    b"-123", b"+123", b"00123", b"foo_bar", b"9name", b"\x7f\x80\x1b", b"\xff\xfe",
    b"\xc3\xa9", b"\xf0\x9f\xa6\x80", b"\xc0\x80", b"\xed\xa0\x80", b"\xf4\x90\x80\x80",
    b"\xe2\x82", b"a--b--", b"one\n\n", bytes(range(256)), bytes(range(127, 139)), b"x" * 40,
)
