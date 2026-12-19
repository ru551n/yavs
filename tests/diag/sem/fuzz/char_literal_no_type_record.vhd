-- yavs-test: std=2008
-- expect: E1330 10:27
-- LRM 5.2.2.1, 9.3.2
-- The same in a record aggregate.
package p is
  type r is record
    a : bit;
    b : bit;
  end record;
  constant c : r := (a => '', b => '1');
end package;
