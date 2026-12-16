# `uuid_v7` is fallible with an explicit timestamp {#uuid-v7-timestamp-fallible}

## Summary

`uuid_v7` is now marked fallible by the compiler when a `timestamp` argument is passed.
The call already failed at runtime for timestamps outside the range representable as
64-bit nanoseconds (before 1678 or after 2262), but the compiler rejected error handling
on such a call as unnecessary. Programs that pass a `timestamp` to `uuid_v7` no longer
compile until the error is handled. `uuid_v7()` without an argument is unaffected.

## Migration

Handle the error with `!` or with error coalescing.

#### Old

```vrl
uuid_v7(parse_timestamp!(.ts, "%+"))
```

#### New

```vrl
uuid_v7!(parse_timestamp!(.ts, "%+"))
```

or

```vrl
uuid_v7(parse_timestamp!(.ts, "%+")) ?? uuid_v7()
```

authors: arpitjain099
