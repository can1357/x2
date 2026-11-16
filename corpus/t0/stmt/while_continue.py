def f():
    while pending:
        if skip:
            continue
        consume()
    return None
