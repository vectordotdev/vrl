`ip_subnet` now handles a `/0` subnet correctly, returning `0.0.0.0` for IPv4 and `::` for IPv6.
Previously the mask calculation overflowed, which panicked in builds with overflow checks enabled
and otherwise returned the address unmasked.

authors: arpitjain099
