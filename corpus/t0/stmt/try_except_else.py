try:
    work()
except Error as error:
    report(error)
else:
    success()
