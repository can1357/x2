# tier: 6
# features: py315, calendar
# expect: stdout
# calendar.standalone_month_name/abbr (3.15) next to the formatting names.
import calendar
print(list(calendar.standalone_month_name))
print(list(calendar.standalone_month_abbr))
print(list(calendar.month_name) == list(calendar.standalone_month_name))
print(len(calendar.standalone_month_name), calendar.standalone_month_name[12], calendar.standalone_month_abbr[0] == "")
print(calendar.standalone_month_name[-1], calendar.standalone_month_abbr[1:3])
print(calendar.month(2026, 2))
print(calendar.TextCalendar(firstweekday=6).formatmonth(2026, 11))
