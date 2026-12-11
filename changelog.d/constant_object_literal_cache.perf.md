Object literals whose values are all literals, such as constant lookup tables, are no
longer rebuilt on every event. Resolving them is 28–41% faster, and a Vector remap
with several constant lookup tables used 6–12% less CPU.

authors: yackushevas
