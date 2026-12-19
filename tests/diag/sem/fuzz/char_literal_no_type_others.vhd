-- yavs-test: std=2008
-- expect: E1330 7:27
-- LRM 5.2.2.1, 9.3.2
-- The same as an element value next to `others`.
package p is
  type v is array (0 to 2) of bit;
  constant c : v := (1 => '', others => '0');
end package;
