def reorder(d):
    del d['left']
    d['extra'] = 1000
    d['left'] = -7
