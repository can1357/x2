try:
    work()
except Error:
    recover()
else:
    success()
finally:
    cleanup()
