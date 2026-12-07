`--cycle` runs faster on designs with many `if` and `case` statements: values in registers stay there across a branch instead of going through memory at every branch and join.
