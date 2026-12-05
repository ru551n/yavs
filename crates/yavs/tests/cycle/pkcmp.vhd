-- `--two-state` (A91): package code called below the top-level unit is two-state: its 'L'/'H'
-- literals are 0/1, an assigned metavalue takes --init-x, a compared one keeps its meaning, and
-- a 'Z' driven through a signal formal stays 'Z'. Called from the testbench it stays four-state,
-- and so does a body that declares a subprogram.
library ieee;
use ieee.std_logic_1164.all;

package pkcmp_pkg is
  function pk_h(x : std_logic) return std_logic;
  function pk_v(x : std_logic) return std_logic;
  function pk_m(x : std_logic) return std_logic;
  function pk_xc(x : std_logic) return std_logic;
  function pk_x(x : std_logic) return std_logic;
  function pk_n(x : std_logic) return std_logic;
  procedure pk_idle(signal s : out std_ulogic_vector);
  procedure pk_idle1(signal s : out std_ulogic);
  function pk_active(signal e : std_logic_vector) return boolean;
  function pk_hsig(signal s : std_logic) return boolean;
  type pk_pt is protected
    impure function get return std_logic;
  end protected;
end package;

package body pkcmp_pkg is
  function pk_h(x : std_logic) return std_logic is
  begin
    if x = 'H' then return '1'; else return '0'; end if;
  end function;
  function pk_v(x : std_logic) return std_logic is
    variable v : std_logic;
  begin
    if x = '1' then v := 'H'; else v := 'L'; end if;
    if v = '1' then return '1'; else return '0'; end if;
  end function;
  function pk_m(x : std_logic) return std_logic is
  begin
    case x is
      when 'L' => return '1';
      when others => return '0';
    end case;
  end function;
  function pk_xc(x : std_logic) return std_logic is
    variable v : std_logic := 'X';
  begin
    if v = 'X' then return '1'; else return x and '0'; end if;
  end function;
  function pk_x(x : std_logic) return std_logic is
  begin
    if x = '0' or x = '1' then return 'X'; else return '0'; end if;
  end function;
  function pk_n(x : std_logic) return std_logic is
    function inner(y : std_logic) return boolean is
    begin
      return y = 'H';
    end function;
  begin
    if inner(x) then return '1'; else return '0'; end if;
  end function;
  procedure pk_idle(signal s : out std_ulogic_vector) is
  begin
    s <= (s'range => 'Z');
  end procedure;
  procedure pk_idle1(signal s : out std_ulogic) is
  begin
    s <= 'Z';
  end procedure;
  -- An event handshake as a verification library writes it: a released line is "ZZ".
  function pk_active(signal e : std_logic_vector) return boolean is
  begin
    return e /= "ZZ";
  end function;
  -- Works on a signal, so four-state: a two-state 1 is no 'H' here.
  function pk_hsig(signal s : std_logic) return boolean is
  begin
    return s = 'H';
  end function;
  -- A method runs its one four-state body: its 'H' reaches two-state code as 1.
  type pk_pt is protected body
    impure function get return std_logic is
    begin
      return 'H';
    end function;
  end protected body;
end package body;

library ieee;
use ieee.std_logic_1164.all;
use work.pkcmp_pkg.all;

entity pkcmp_dut is
  port (
    clk : in std_logic; o : out std_logic_vector(6 downto 0); n : out std_logic;
    zb : out std_logic_vector(1 downto 0); z1, z2 : out std_logic;
    ev : in std_logic_vector(1 downto 0); act, pm, hs : out std_logic);
end entity;

architecture rtl of pkcmp_dut is
  constant C1 : std_logic := '1';
  signal u : std_logic := '0';
  -- Two-state code of the architecture: its 'Z' through a signal formal stays 'Z' too.
  procedure a_idle(signal s : out std_ulogic) is
  begin
    s <= 'Z';
  end procedure;
begin
  process (clk) begin
    if rising_edge(clk) then u <= not u; end if;
  end process;
  o(0) <= pk_h(u);
  o(1) <= pk_v(u);
  o(2) <= pk_m(u);
  o(3) <= pk_xc(u);
  o(4) <= pk_x(u);
  o(5) <= '0';
  process (clk)
    variable p : pk_pt;
  begin
    if rising_edge(clk) then
      pm <= p.get;
    end if;
  end process;
  act <= '1' when pk_active(ev) else '0';
  hs <= '1' when pk_hsig(u) else '0';
  n <= pk_n(u);
  o(6) <= pk_h(C1);
  process begin
    pk_idle(zb);
    pk_idle1(z1);
    a_idle(z2);
    wait;
  end process;
end architecture;

library ieee;
use ieee.std_logic_1164.all;
use work.pkcmp_pkg.all;

entity pkcmp is
end entity;

architecture tb of pkcmp is
  signal clk : std_logic := '0';
  signal o : std_logic_vector(6 downto 0);
  signal zb : std_logic_vector(1 downto 0);
  signal n, z1, z2, act, pm, hs : std_logic;
  signal ev : std_logic_vector(1 downto 0) := "ZZ";
  signal tq, th : std_logic := '0';
begin
  dut : entity work.pkcmp_dut port map (clk, o, n, zb, z1, z2, ev, act, pm, hs);
  -- Logic of the top-level unit calls the four-state body too, also in the region.
  process (clk) begin
    if rising_edge(clk) then tq <= not tq; end if;
  end process;
  th <= pk_h(tq);
  process
    type cnt_t is array (0 to 6) of natural;
    variable c : cnt_t := (others => 0);
    variable z, tb, nn, h, m : natural := 0;
    variable t : std_logic := '0';
  begin
    for i in 1 to 16 loop
      clk <= '1'; wait for 5 ns;
      clk <= '0'; wait for 5 ns;
      for k in c'range loop
        if o(k) = '1' then c(k) := c(k) + 1; end if;
      end loop;
      if zb = "ZZ" and z1 = 'Z' and z2 = 'Z' and act = '0' then z := z + 1; end if;
      if n = '1' then nn := nn + 1; end if;
      if th = '1' then h := h + 1; end if;
      if pm = '1' then m := m + 1; end if;
      if hs = '1' then nn := nn + 1; end if;
      -- The testbench's own calls run the four-state bodies.
      t := not t;
      if pk_h(t) = '1' or pk_xc(t) = '0' then tb := tb + 1; end if;
    end loop;
    report "o=" & integer'image(c(0)) & "," & integer'image(c(1)) & "," & integer'image(c(2)) & ","
      & integer'image(c(3)) & "," & integer'image(c(4)) & "," & integer'image(c(5)) & ","
      & integer'image(c(6)) & " n=" & integer'image(nn) & " z=" & integer'image(z) & " tb=" & integer'image(tb) & " h=" & integer'image(h)
      & " m=" & integer'image(m);
    wait;
  end process;
end architecture;
