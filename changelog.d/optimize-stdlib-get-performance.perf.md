`get` now reads fields from event targets, metadata, and local variables without deep-cloning the queried payload, significantly reducing latency and allocations on large objects and arrays. Constant path arrays are pre-compiled once, owned temporaries move the selected value out directly, and dynamic lookups avoid building an owned path on each call.

authors: jimmystewpot
