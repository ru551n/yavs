-- `--two-state` below the top: a register record of more than 32 leaves, reset field by field from
-- a constant made by a function, and an array of records whose elements a generate loop drives
-- one each, both resolved, are read whole at every edge without a map (`two_map_calls`).
library ieee;
use ieee.std_logic_1164.all;

package two_state_partrec_fn is
  function zero16 return std_logic_vector;
end package;

package body two_state_partrec_fn is
  function zero16 return std_logic_vector is
  begin
    return x"0000";
  end function;
end package body;

library ieee;
use ieee.std_logic_1164.all;
use work.two_state_partrec_fn.all;

package two_state_partrec_pkg is
  type bit_t is record
    b : std_logic;
  end record;
  type bits_t is array (0 to 39) of bit_t;
  type regs_t is record
    pc : std_logic_vector(15 downto 0);
    flags : bits_t;
  end record;
  type wp_t is record
    addr : std_logic_vector(7 downto 0);
    en : std_logic;
  end record;
  type wps_t is array (0 to 19) of wp_t;
  constant RRES : regs_t := (pc => zero16, flags => (others => (b => '0')));
end package;

library ieee;
use ieee.std_logic_1164.all;
use ieee.numeric_std.all;
use work.two_state_partrec_pkg.all;

entity two_state_partrec_dut is
  port (clk, rst : in std_ulogic; sum : out natural);
end entity;

architecture rtl of two_state_partrec_dut is
  signal r, rin : regs_t;
  signal wp : wps_t;
  function ones(r : regs_t; wp : wps_t) return natural is
    variable c : natural := 0;
  begin
    for i in r.flags'range loop
      if r.flags(i).b = '1' then
        c := c + 1;
      end if;
    end loop;
    for i in wp'range loop
      if wp(i).en = '1' then
        c := c + 1;
      end if;
    end loop;
    return c;
  end function;
begin
  g : for i in wps_t'range generate
    process (clk)
    begin
      if rising_edge(clk) then
        wp(i) <= (addr => std_logic_vector(to_unsigned(i, 8)), en => r.pc(i mod 16));
      end if;
    end process;
  end generate;
  regs : process (clk)
  begin
    if rising_edge(clk) then
      r <= rin;
      if rst = '1' then
        r.pc <= RRES.pc;
        r.flags <= RRES.flags;
      end if;
    end if;
  end process;
  comb : process (r, wp)
    variable v : regs_t;
  begin
    v := r;
    v.pc := std_logic_vector(unsigned(r.pc) + 1);
    v.flags(to_integer(unsigned(r.pc(5 downto 0))) mod 40).b :=
      not r.flags(to_integer(unsigned(r.pc(5 downto 0))) mod 40).b;
    rin <= v;
  end process;
  process (clk)
    variable s : natural := 0;
  begin
    if falling_edge(clk) then
      s := s + ones(r, wp);
      sum <= s;
    end if;
  end process;
end architecture;

library ieee;
use ieee.std_logic_1164.all;

entity two_state_partrec is
end entity;

architecture tb of two_state_partrec is
  signal clk, rst : std_ulogic := '0';
  signal sum : natural;
begin
  dut : entity work.two_state_partrec_dut port map (clk, rst, sum);
  process
  begin
    rst <= '1';
    for i in 1 to 60 loop
      clk <= '1';
      wait for 5 ns;
      clk <= '0';
      wait for 5 ns;
      rst <= '0';
    end loop;
    report "sum=" & integer'image(sum);
    wait;
  end process;
end architecture;
