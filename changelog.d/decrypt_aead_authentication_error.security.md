The `decrypt` function now returns an error when ciphertext authentication fails for the `AES-128-SIV`, `AES-256-SIV`, `CHACHA20-POLY1305`, `XCHACHA20-POLY1305`, and `XSALSA20-POLY1305` algorithms. Previously, a malformed ciphertext, or one encrypted with a different key, caused a panic that stopped the process.

authors: JinchengCao
