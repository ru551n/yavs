-- Under --two-state a composite constant whose value is not folded (made by a function, a
-- package deferred constant, a record built from other constants or from a generic), read as a
-- whole in a process body, takes the bits its literal takes at that read: two sites differ under
-- random, two instances keep their own values. Fields of 1, 63, 64, 65 and 128 elements and a
-- scalar, std_match operands, a 'Z' driven onto a resolved signal, a wait process, a concurrent
-- assignment, a function's constant made from its parameter (mapped per call), and constants
-- whose size is known at run time only, under and over the size cap of the copy.
library ieee;
use ieee.std_logic_1164.all;

package cycle_litobj_fn is
  type rec_t is record
    a : std_ulogic_vector(0 downto 0);
    b : std_ulogic_vector(62 downto 0);
    c : std_ulogic_vector(63 downto 0);
    d : std_ulogic_vector(64 downto 0);
    w : std_ulogic_vector(127 downto 0);
    s : std_ulogic;
    k : natural;
  end record;
  function mk (m : std_ulogic) return rec_t;
  function mkv (m : std_ulogic) return std_logic_vector;
  function width (n : natural) return natural;
end package;

package body cycle_litobj_fn is
  function mk (m : std_ulogic) return rec_t is
  begin
    return (a => (others => m), b => (5 => '1', 40 => 'U', 62 => 'H', others => m),
            c => (0 => 'W', 63 => '-', 30 => 'L', others => m), d => (64 => '1', 1 => 'Z', others => m),
            w => (7 => '1', others => m), s => m, k => 3);
  end function;

  function mkv (m : std_ulogic) return std_logic_vector is
  begin
    return (0 => m, 1 => '1', 2 => 'X', 3 => m);
  end function;

  function width (n : natural) return natural is
  begin
    return n;
  end function;
end package body;

library ieee;
use ieee.std_logic_1164.all;
use work.cycle_litobj_fn.all;

package cycle_litobj_pkg is
  constant pq : rec_t := mk('X');
  constant pd : rec_t;
  constant pp : std_ulogic_vector(0 to 3) := std_ulogic_vector(mkv('-'));
  constant pz : std_logic_vector(0 to 3) := mkv('Z');
  -- Sizes known at run time only: one under the copy's size cap, one over it.
  constant pn : natural := width(65);
  type rec2_t is record
    x : std_ulogic_vector(pn - 1 downto 0);
    y : std_ulogic;
  end record;
  constant psmall : rec2_t := (x => (3 => '1', 64 => 'W', others => 'X'), y => 'U');
  constant pbig : std_ulogic_vector(0 to pn * 2048 - 1) := (5 => '1', 7 => 'U', others => 'X');
end package;

package body cycle_litobj_pkg is
  constant pd : rec_t := mk('U');
end package body;

library ieee;
use ieee.std_logic_1164.all;
use ieee.numeric_std.all;
use work.cycle_litobj_fn.all;
use work.cycle_litobj_pkg.all;

entity cycle_litobj_dut is
  generic (g : std_ulogic);
  port (clk : in std_ulogic; v : out std_ulogic_vector(0 to 1609); w : out std_ulogic_vector(0 to 195); m : out std_ulogic_vector(0 to 1);
        z : out std_logic_vector(0 to 3); f : out std_ulogic_vector(0 to 3));
end entity;

architecture rtl of cycle_litobj_dut is
  constant ax : rec_t := mk(g);
  constant gen : rec_t := (s => g, a => (0 => g), b => (others => g), c => pq.c,
                           d => (others => g), w => (others => '-'), k => 0);
  constant fc : std_ulogic_vector(0 to 3) := (0 => g, others => pq.s);

  function pick (n : natural) return std_ulogic_vector is
    constant lc : std_ulogic_vector(0 to 3) := fc(n mod 4) & 'X' & fc((n + 1) mod 4) & 'U';
  begin
    return lc;
  end function;

  function flat (r : rec_t) return std_ulogic_vector is
  begin
    return r.a & r.b & r.c & r.d & r.w & r.s;
  end function;
begin
  process (clk)
    variable r1, r2 : rec_t;
    variable s1, s2 : rec2_t;
    variable b1, b2 : std_ulogic_vector(0 to pn * 2048 - 1);
  begin
    if rising_edge(clk) then
      r1 := pq;
      r2 := pq;
      s1 := psmall;
      s2 := psmall;
      b1 := pbig;
      b2 := pbig;
      w <= s1.x & s1.y & s2.x & s2.y & b1(0 to 15) & b1(b1'high - 15 to b1'high) & b2(0 to 15) & b2(b2'high - 15 to b2'high);
      if std_match("1101", pp) then
        m(0) <= '1';
      else
        m(0) <= '0';
      end if;
      v(0 to 321) <= flat(r1);
      v(322 to 643) <= flat(r2);
      v(644 to 965) <= flat(gen);
      v(966 to 1287) <= flat(ax);
    end if;
  end process;

  process
    variable r : rec_t;
    variable n : natural := 0;
  begin
    wait until rising_edge(clk);
    r := pd;
    v(1288 to 1609) <= flat(r);
    m(1) <= pd.s;
    f <= pick(n);
    n := n + 1;
  end process;

  z <= pz;
end architecture;

library ieee;
use ieee.std_logic_1164.all;

entity cycle_litobj is
end entity;

architecture tb of cycle_litobj is
  signal clk : std_ulogic := '0';
  signal v0, v1 : std_ulogic_vector(0 to 1609);
  signal w0, w1 : std_ulogic_vector(0 to 195);
  signal m0, m1 : std_ulogic_vector(0 to 1);
  signal z0, z1 : std_logic_vector(0 to 3);
  signal f0, f1 : std_ulogic_vector(0 to 3);
begin
  d0 : entity work.cycle_litobj_dut generic map ('0') port map (clk, v0, w0, m0, z0, f0);
  d1 : entity work.cycle_litobj_dut generic map ('1') port map (clk, v1, w1, m1, z1, f1);
  process
  begin
    for i in 0 to 2 loop
      wait for 5 ns;
      clk <= '1';
      wait for 5 ns;
      report "v=" & to_string(v0) & " " & to_string(v1) & " m=" & to_string(m0) & to_string(m1)
        & " z=" & to_string(z0) & to_string(z1) & " f=" & to_string(f0) & to_string(f1)
        & " w=" & to_string(w0) & to_string(w1);
      clk <= '0';
    end loop;
    wait;
  end process;
end architecture;
