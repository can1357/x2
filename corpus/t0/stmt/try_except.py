try:
    work()
except Error:
    recover()
except (Other, Third) as error:
    report(error)
