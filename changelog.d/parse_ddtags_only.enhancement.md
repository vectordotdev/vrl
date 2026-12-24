Added an optional `only` parameter to `parse_ddtags` that keeps just the listed tag keys, for example `parse_ddtags(.ddtags, only: ["env", "service"])`. Keys match regardless of ASCII case. With `multivalue: false`, parsing stops as soon as every listed key is found.

authors: eliebleton-manomano
