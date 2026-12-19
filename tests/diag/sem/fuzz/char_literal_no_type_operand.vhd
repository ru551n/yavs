-- yavs-test: std=2008
-- expect: E1330 6:27
-- LRM 5.2.2.1, 9.3.2
-- The same as operands with no context: the first one is reported.
package p is
  constant c : boolean := '' = '';
end package;
