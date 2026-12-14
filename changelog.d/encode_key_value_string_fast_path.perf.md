`encode_key_value` and `encode_logfmt` now write string values without copying them first, and copy strings that need no escaping in one step instead of character by character.

authors: felipe1fan
