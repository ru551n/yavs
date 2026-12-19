-- yavs-test: std=2008
-- expect: E1330 9:56
-- LRM 5.2.2.1, 9.3.2
-- A character no visible type lists, as an element value in a 3-D named aggregate (#1222): reported, no orphan row for the HIR check.
package p2 is
  type remains is (r0, r1);
  type cell is array (bit, boolean) of bit;
  type m3 is array (remains, bit) of cell;
  constant b : m3 := (r0 => ('0' => (('0' => (false => '', true => '0'), '1' => (false => '0', true => '1'))), others => (others => (others => '1'))), others => (others => (others => (others => '0'))));
end package;
