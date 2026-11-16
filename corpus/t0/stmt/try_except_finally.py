try:
    work()
except Error:
    recover()
finally:
    cleanup()
