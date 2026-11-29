def write(rows, index, value):
    for row in rows:
        row[0] = value
        row[index] = value
        row[2:5] = row[2:5][::-1]
        row.pop()
        row.append(value)
