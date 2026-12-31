Comparisons (`==`, `!=`, `<`, `<=`, `>`, `>=`) no longer copy operands that are literals, local variables, or event, metadata, or variable paths, which makes them faster, especially on strings, arrays, and objects. Comparisons between computed values, such as function results, are unchanged.

authors: dd-sebastien-lb
