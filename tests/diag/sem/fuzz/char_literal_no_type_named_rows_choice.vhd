-- yavs-test: std=2008
-- expect: E1330 9:41
-- LRM 5.2.2.1, 9.3.2
-- A character no visible type lists, as a choice of a row of a 2-D aggregate whose later row is valid (#1218): reported, no orphan row for the HIR check.
entity func_test3 is end entity;
architecture fum of func_test3 is
  type remains is (r0, r1);
  type branch is array (remains, bit) of remains;
  constant br_table : branch := (r0 => ('' => r0, '1' => r1), r1 => ('0' => r1, '1' => r0));
begin
end architecture;
