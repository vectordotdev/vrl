Improved `Value::Timestamp` RFC 3339 rendering performance across serialization, formatting, and string conversion. Users may see ~23% faster serialization for typical log events with timestamps and ~55% faster for timestamp-heavy payloads.

authors: thomasqueirozb
