-- yavs-test: std=2008
-- expect: E1330 7:23
-- LRM 5.2.2.1, 9.3.2
-- The same in positional rows.
package p is
  type m is array (0 to 1, bit) of bit;
  constant c : m := (('', '1'), ('0', '1'));
end package;
