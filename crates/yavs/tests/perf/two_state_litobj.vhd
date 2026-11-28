-- `--two-state --init-x=1`: record constants with metavalues whose values are not folded (made by a
-- function in a package and in the architecture) read whole at every edge map once per process
-- and read site, not at each read.
library ieee;
use ieee.std_logic_1164.all;
package two_state_litobj_fn is
  type reg_t is record
    a : std_ulogic_vector(7 downto 0);
    b : std_ulogic;
  end record;
  function mk (m : std_ulogic) return reg_t;
end package;
package body two_state_litobj_fn is
  function mk (m : std_ulogic) return reg_t is
  begin
    return (a => "0101" & m & m & "X1", b => m);
  end function;
end package body;

library ieee;
use ieee.std_logic_1164.all;
use work.two_state_litobj_fn.all;
package two_state_litobj_pkg is
  constant PINIT : reg_t := mk('U');
end package;

library ieee;
use ieee.std_logic_1164.all;
use work.two_state_litobj_fn.all;
use work.two_state_litobj_pkg.all;
entity two_state_litobj is
end entity;
architecture a of two_state_litobj is
  constant AINIT : reg_t := mk('-');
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
      if r.a(7 downto 4) = "0101" then acc := acc + 1; end if;
      if s.a(1) = '1' then acc := acc + 2; end if;
      if r.b = s.b then acc := acc + 4; end if;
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
