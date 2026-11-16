error = None
def f():
    try:
        work()
    except Error as error:
        callback = lambda: error
    return error, callback
