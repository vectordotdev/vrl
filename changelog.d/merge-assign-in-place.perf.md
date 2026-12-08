Optimized object merge assignments (`target |= expr` and `target = target | expr`) to merge in place when the RHS cannot mutate the target and the target opts in via `Target::supports_in_place_mutation`, avoiding cloning the target object and rebuilding the underlying `ObjectMap`.

authors: lukesteensen
