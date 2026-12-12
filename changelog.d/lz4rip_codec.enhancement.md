The `encode_lz4` and `decode_lz4` functions now use the `lz4rip` crate instead of `lz4_flex`.
`encode_lz4` takes less time per event, and `decode_lz4` no longer keeps a buffer of `buf_size` (1 MB by default) for each decoded value.
For compressible input, `encode_lz4` output bytes can differ from earlier versions. The output stays a standard LZ4 block that any LZ4 decoder reads.

authors: paddor
