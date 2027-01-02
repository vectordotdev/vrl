Fixed `parse_syslog` assigning the wrong year to timestamps without a year around New Year when the
configured timezone is not UTC. The year is now inferred from the current date in that timezone
instead of in UTC.

authors: nickboy
