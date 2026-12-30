Comparisons (`==`, `!=`, `<`, `<=`, `>`, `>=`) run faster when their operands are literals, local variables, or event, metadata, or variable paths: the values are now compared in place instead of being copied first.

authors: dd-sebastien-lb
