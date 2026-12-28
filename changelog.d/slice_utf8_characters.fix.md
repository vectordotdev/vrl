The `slice` function now slices strings by characters instead of bytes, matching `truncate` and `strlen`. Previously, slicing a string containing multi-byte characters (emoji, CJK, accented letters) could cut a character in half and return invalid UTF-8. Byte buffers that are not valid UTF-8 are still sliced by bytes.

authors: kokhlo
