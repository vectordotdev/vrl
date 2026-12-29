The `parse_key_value` function no longer lets a standalone key swallow the following `key: value` pair in lenient whitespace mode. For example, parsing `field1:\tfield2:2` with `field_delimiter: "\t"` and `accept_standalone_key: true` now yields `{"field1": true, "field2": "2"}` instead of `{"field1": "field2:2"}`.

authors: kokhlo
