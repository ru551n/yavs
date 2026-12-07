-- `--two-state` without `--init-x`: record constants whose type a generic sizes (not folded), read
-- whole at every edge as a register reset `v := r_init`, map once per process and read site.
library ieee;
use ieee.std_logic_1164.all;
package two_state_constmap_pkg is
  type sub_t is record
    a : std_ulogic_vector(7 downto 0);
    b : std_ulogic;
    d : std_ulogic;
  end record;
  constant SUB_INIT : sub_t := (a => "0101HL-1", others => 'U');
end package;

library ieee;
use ieee.std_logic_1164.all;
use work.two_state_constmap_pkg.all;
entity two_state_constmap is
  generic (W : positive := 3);
end entity;
architecture a of two_state_constmap is
  type reg_t is record
    s : sub_t;
    v : std_ulogic_vector(W - 1 downto 0);
    c : std_ulogic;
  end record;
  constant PINIT : reg_t := (s => SUB_INIT, v => (0 => 'H', others => 'X'), c => 'H');
  constant AINIT : reg_t := (s => SUB_INIT, v => (others => 'L'), c => 'W');
  signal clk : std_ulogic := '0';
  signal n : natural := 0;
begin
  process (clk)
    variable r, s : reg_t;
    variable acc : natural := 0;
  begin
    if rising_edge(clk) then
      r := PINIT;
      s := AINIT;
      if r.s.a(7 downto 2) = "010110" then acc := acc + 1; end if;
      if s.s.a(1) = '0' and r.v(0) = '1' and r.v(1) = '0' then acc := acc + 2; end if;
      if r.c = '1' and s.c = '0' then acc := acc + 4; end if;
      n <= acc;
    end if;
  end process;
  process
  begin
    for i in 1 to 300 loop
      clk <= '1'; wait for 1 ns; clk <= '0'; wait for 1 ns;
    end loop;
    report "acc=" & integer'image(n);
    wait;
  end process;
end architecture;
