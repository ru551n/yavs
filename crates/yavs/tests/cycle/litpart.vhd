-- A87 follow-up: under --two-state a part of a constant read by a run-time index takes the bits
-- its literal takes at that place, numbered from the part's own first element: rows with the
-- same metavalues give the same bits at one site, two sites differ under random. Fields of
-- 1, 63, 64, 65 and 128 elements, a scalar field, a whole record, a row and an element of a
-- logic array (one and two dimensions), a two-level chain, std_match operands, a 'Z' driven
-- onto a resolved signal and a slice.
library ieee;
use ieee.std_logic_1164.all;
use ieee.numeric_std.all;

entity cycle_litpart_dut is
  port (clk : in std_ulogic; n : in natural; v : out std_ulogic_vector(0 to 545);
        z : out std_logic);
end entity;

architecture rtl of cycle_litpart_dut is
  type rec_t is record
    a : std_ulogic_vector(0 downto 0);
    b : std_ulogic_vector(62 downto 0);
    c : std_ulogic_vector(63 downto 0);
    d : std_ulogic_vector(64 downto 0);
    s : std_ulogic;
  end record;
  type tab_t is array (0 to 3) of rec_t;
  constant x63 : std_ulogic_vector(62 downto 0) := (5 => '1', 40 => 'U', 62 => 'H', others => 'X');
  constant x64 : std_ulogic_vector(63 downto 0) := (0 => 'W', 63 => '-', 30 => 'L', others => 'X');
  constant x65 : std_ulogic_vector(64 downto 0) := (64 => '1', 1 => 'Z', others => 'U');
  constant tab : tab_t := (("X", x63, x64, x65, 'U'), ("U", x63, x64, x65, 'X'),
                           ("1", x63, x64, x65, 'W'), ("-", x63, x64, x65, '0'));
  type rows_t is array (0 to 3) of std_ulogic_vector(64 downto 0);
  constant rows : rows_t := (x65, x65, (others => 'X'), x65);
  type wide_t is array (0 to 1) of std_ulogic_vector(127 downto 0);
  constant wide : wide_t := ((others => 'X'), (7 => '1', others => 'U'));
  type grid_t is array (0 to 1, 0 to 1) of std_ulogic_vector(3 downto 0);
  constant grid : grid_t := (("XU10", "XXXX"), ("-ZLH", "UUUU"));
  type small_t is record
    m : std_ulogic_vector(5 downto 0);
  end record;
  type sub_t is array (0 to 1) of small_t;
  type big_t is record
    k : natural;
    sub : sub_t;
  end record;
  type bigtab_t is array (0 to 3) of big_t;
  constant bt : bigtab_t := (others => (1, (others => (m => "XX01UU"))));
  constant flat : std_ulogic_vector(0 to 11) := "XUW-Z01LHXUX";
  type pat_t is array (0 to 3) of std_ulogic_vector(1 downto 0);
  constant pat : pat_t := (others => "1-");
  constant zt : std_logic_vector(0 to 3) := "Z1ZX";
begin
  process (clk)
    variable r : rec_t;
    variable k : natural;
    variable m, m2 : std_ulogic;
  begin
    if rising_edge(clk) then
      k := n mod 2;
      r := tab(n);
      if std_match(x"0000000000000000", tab(n).c) then
        m := '1';
      else
        m := '0';
      end if;
      if std_match("11", pat(n)) then
        m2 := '1';
      else
        m2 := '0';
      end if;
      z <= zt(n);
      v <= tab(n).a & tab(n).b & tab(n).c & tab(n).d & tab(n).s
           & tab(n).d & r.d & r.a & r.s
           & rows(n) & rows(n)(n) & wide(k) & grid(k, 1 - k) & grid(k, k)(n)
           & bt(n).sub(k).m & bt(n).sub(1 - k).m & flat(n) & flat(n + 4) & flat(n to n + 3)
           & m & tab(n).b(n) & m2;
    end if;
  end process;
end architecture;

library ieee;
use ieee.std_logic_1164.all;

entity cycle_litpart is
end entity;

architecture tb of cycle_litpart is
  signal clk : std_ulogic := '0';
  signal v : std_ulogic_vector(0 to 545);
  signal z : std_logic;
  signal n : natural := 0;
begin
  dut : entity work.cycle_litpart_dut port map (clk, n, v, z);
  process
  begin
    for i in 0 to 3 loop
      n <= i;
      wait for 5 ns;
      clk <= '1';
      wait for 5 ns;
      report "v=" & to_string(v) & " z=" & std_logic'image(z);
      clk <= '0';
    end loop;
    wait;
  end process;
end architecture;
