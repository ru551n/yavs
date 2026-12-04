-- --two-state: a resolved signal whose elements each have at most one driver, from several
-- processes (a generate loop, an out port of an instance), or driven from a reset constant that
-- holds no 'Z' (through other constants, a generic, a function's result, as elaborated in each
-- instance), is read without a map. One with an element driven twice (by the loop and a process),
-- by an out port with a metavalue default, forced, or driven from a constant that holds 'Z' (an
-- element of another constant, a function's result, a generic of one instance, a partial
-- aggregate, an alias) is still mapped ('1' and 'H' are 1, anything else 0). `ones` counts the
-- elements read as 1, and those read as 0 in hundreds.
library ieee;
use ieee.std_logic_1164.all;

package cleanpart_fn is
  function fz return std_logic_vector;
end package;

package body cleanpart_fn is
  function fz return std_logic_vector is
  begin
    return "Z1Z1";
  end function;
end package body;

library ieee;
use ieee.std_logic_1164.all;
use work.cleanpart_fn.all;

package cleanpart_pkg is
  type rec_t is record
    a : std_logic_vector(3 downto 0);
    b : std_logic;
  end record;
  constant CZ0 : std_logic_vector(3 downto 0) := "1Z01";
  constant K_OK0 : rec_t := (a => "0110", b => '1');
  constant K_OK : rec_t := (a => K_OK0.a, b => K_OK0.b);
  constant K_Z : rec_t := (a => (3 => CZ0(2), others => '1'), b => '0');
  constant K_F : rec_t := (a => fz, b => '1');
  constant K_X : rec_t := (a => "1X0U", b => 'X');
end package;

library ieee;
use ieee.std_logic_1164.all;

entity cleanpart_sub is
  port (clk : in std_ulogic; o : out std_logic := 'X');
end entity;

architecture rtl of cleanpart_sub is
begin
  process (clk)
  begin
    if falling_edge(clk) then
      o <= '1';
    end if;
  end process;
end architecture;

library ieee;
use ieee.std_logic_1164.all;

entity cleanpart_gen is
  generic (G : std_logic);
  port (clk : in std_ulogic; n : out natural);
end entity;

architecture rtl of cleanpart_gen is
  constant C : std_logic_vector(3 downto 0) := (3 => G, others => '1');
  signal s : std_logic_vector(3 downto 0);
begin
  process (clk)
    variable cnt : natural := 0;
  begin
    if falling_edge(clk) then
      s <= C;
    end if;
    if rising_edge(clk) then
      for i in s'range loop
        if s(i) = '1' then
          cnt := cnt + 1;
        elsif s(i) = '0' then
          cnt := cnt + 100;
        end if;
      end loop;
      n <= cnt;
    end if;
  end process;
end architecture;

library ieee;
use ieee.std_logic_1164.all;
use work.cleanpart_pkg.all;

entity cleanpart_dut is
  port (clk : in std_ulogic; n : out integer_vector(0 to 9); n_g1, n_gz : out natural);
end entity;

architecture rtl of cleanpart_dut is
  signal g_ok, g_two, g_port, g_forced, g_alias : std_logic_vector(3 downto 0);
  signal r_ok, r_z, r_f, r_x, r_pa : rec_t;
  alias al : std_logic_vector(1 downto 0) is g_alias(3 downto 2);
  function ones(v : std_ulogic_vector) return natural is
    variable c : natural := 0;
  begin
    for i in v'range loop
      if v(i) = '1' then
        c := c + 1;
      elsif v(i) = '0' then
        c := c + 100;
      end if;
    end loop;
    return c;
  end function;
  function ones(r : rec_t) return natural is
  begin
    return ones(std_ulogic_vector(r.a)) + ones(std_ulogic_vector'(0 => r.b));
  end function;
begin
  g : for i in 0 to 3 generate
    process (clk)
    begin
      if falling_edge(clk) then
        g_ok(i) <= '1';
        g_two(i) <= '1';
        g_forced(i) <= '0';
      end if;
    end process;
  end generate;
  gp : for i in 0 to 2 generate
    g_port(i) <= '0' when clk = '0' else '1';
  end generate;
  sub : entity work.cleanpart_sub port map (clk, g_port(3));
  g1 : entity work.cleanpart_gen generic map (G => '1') port map (clk, n_g1);
  gz : entity work.cleanpart_gen generic map (G => 'Z') port map (clk, n_gz);
  ga : for i in 0 to 1 generate
    g_alias(i) <= '1' when clk = '0' else '0';
  end generate;
  al <= "Z1";
  -- Element 0 has a second driver, which disagrees.
  g_two(0) <= '0' when clk = '0' else '0';
  -- Registers driven field by field from reset constants.
  process (clk)
  begin
    if falling_edge(clk) then
      r_ok.a <= K_OK.a;
      r_ok.b <= K_OK.b;
      r_z.a <= K_Z.a;
      r_z.b <= K_Z.b;
      r_f.a <= K_F.a;
      r_f.b <= K_F.b;
      r_x <= K_X;
      r_pa.a(1 downto 0) <= (1 => 'Z', 0 => '1');
      r_pa.b <= '1';
    end if;
  end process;
  process (clk)
  begin
    if falling_edge(clk) then
      r_pa.a(3 downto 2) <= "11";
    end if;
  end process;
  process (clk)
    variable c : integer_vector(0 to 9) := (others => 0);
  begin
    if rising_edge(clk) then
      c := (c(0) + ones(std_ulogic_vector(g_ok)), c(1) + ones(std_ulogic_vector(g_two)),
        c(2) + ones(std_ulogic_vector(g_port)), c(3) + ones(std_ulogic_vector(g_forced)),
        c(4) + ones(std_ulogic_vector(g_alias)), c(5) + ones(r_ok), c(6) + ones(r_z),
        c(7) + ones(r_f), c(8) + ones(r_x), c(9) + ones(r_pa));
      n <= c;
    end if;
  end process;
end architecture;

library ieee;
use ieee.std_logic_1164.all;

entity cleanpart is
end entity;

architecture tb of cleanpart is
  signal clk : std_ulogic := '0';
  signal n : integer_vector(0 to 9);
  signal n_g1, n_gz : natural;
begin
  dut : entity work.cleanpart_dut port map (clk, n, n_g1, n_gz);
  process
  begin
    << signal .cleanpart.dut.g_forced : std_logic_vector(3 downto 0) >> <= force "1UX1";
    for i in 1 to 4 loop
      clk <= '1';
      wait for 5 ns;
      clk <= '0';
      wait for 5 ns;
    end loop;
    report "ok=" & integer'image(n(0)) & " two=" & integer'image(n(1)) & " port="
      & integer'image(n(2)) & " forced=" & integer'image(n(3)) & " alias="
      & integer'image(n(4)) & " rok=" & integer'image(n(5)) & " rz=" & integer'image(n(6))
      & " rf=" & integer'image(n(7)) & " rx=" & integer'image(n(8)) & " pa="
      & integer'image(n(9)) & " g1=" & integer'image(n_g1) & " gz=" & integer'image(n_gz);
    wait;
  end process;
end architecture;
