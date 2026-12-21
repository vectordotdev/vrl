# `uuid_v7` is fallible with an explicit timestamp {#uuid-v7-timestamp-fallible}

## Summary

The compiler now treats `uuid_v7` as fallible when you pass a `timestamp` argument.
The call already failed at runtime for timestamps that 64-bit nanoseconds can't
represent (roughly before September 1677 or after April 2262). However, the compiler
rejected error handling on these calls as unnecessary. Programs that pass a `timestamp`
to `uuid_v7` don't compile until they handle the error. Calls to `uuid_v7()` without
an argument are unaffected.

## Migration

Handle the error with `!`, which aborts the program on failure, or with error coalescing (`??`), which falls back to another value. The coalescing example below falls back to a UUID based on the current time.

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
