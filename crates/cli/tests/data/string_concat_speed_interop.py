def verify_concat(text):
    expected = "01234567" * 512 + "é界🙂"
    assert type(text) is str and len(text) == 4099
    assert text.encode("utf-8") == expected.encode("utf-8")
    assert {text: True}[expected]
    return text[-5:]


def raw_halves():
    return "\ud83d\ude42"


def has_unmerged_halves(text):
    return [ord(char) for char in text] == [0x1F642, 0xD83D, 0xDE42]
