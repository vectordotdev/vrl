`ip_subnet` no longer panics (debug builds) or returns the address unmasked (release builds) when given a `/0` prefix length. It now returns `0.0.0.0` for IPv4 and `::` for IPv6.

authors: Shriraj1901
