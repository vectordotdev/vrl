`parse_key_value` now accepts a single trailing `field_delimiter` at the end of the line, as in `a=1; b=2;`. Such lines are common in sudo logs (`COMMAND=/usr/bin/psql;`) and used to fail with `could not parse whole line successfully`.

authors: kokhlo
