# `to_float` is fallible for timestamps {#to-float-timestamp-fallible}

## Summary

`to_float` is now marked fallible by the compiler when the argument is known to be a
timestamp. The conversion already failed at runtime for timestamps outside the range
representable as 64-bit nanoseconds (roughly before 1677 or after 2262), but the compiler
rejected error handling on such a call as unnecessary. Programs that call `to_float` on a
value the compiler knows is a timestamp no longer compile until the error is handled.
Calls on values of other known types are unaffected.

## Migration

Handle the error with `!` or with error coalescing.

#### Old

```vrl
to_float(parse_timestamp!(.ts, "%+"))
```

#### New

```vrl
to_float!(parse_timestamp!(.ts, "%+"))
```

or

```vrl
to_float(parse_timestamp!(.ts, "%+")) ?? 0.0
```

authors: arpitjain099
