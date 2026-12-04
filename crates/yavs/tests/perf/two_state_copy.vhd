-- `--two-state` below the top: concurrent copies of signals that hold only 0 and 1 (a register,
-- another such copy) run in the kernel (`copy_forwards`); copies of a port the testbench feeds
-- and of a forced signal keep their lowered code, which maps what they read.
library ieee;
use ieee.std_logic_1164.all;

entity two_state_copy_dut is
  port (
    clk : in std_ulogic;
    pin : in std_ulogic_vector(3 downto 0);
    n_ok, n_chain, n_pin, n_forced : out natural);
end entity;

architecture rtl of two_state_copy_dut is
  signal q, q_f : std_ulogic_vector(3 downto 0);
  signal c_ok, c_chain, c_pin, c_forced : std_ulogic_vector(3 downto 0);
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
begin
  c_ok <= q;
  c_chain <= c_ok;
  c_pin <= pin;
  c_forced <= q_f;
  process (clk)
    variable c : integer_vector(0 to 3) := (others => 0);
  begin
    if rising_edge(clk) then
      q <= not q(2 downto 0) & q(3);
      q_f <= q;
      c := (c(0) + ones(c_ok), c(1) + ones(c_chain), c(2) + ones(c_pin), c(3) + ones(c_forced));
      n_ok <= c(0);
      n_chain <= c(1);
      n_pin <= c(2);
      n_forced <= c(3);
    end if;
  end process;
end architecture;

library ieee;
use ieee.std_logic_1164.all;

entity two_state_copy is
end entity;

architecture tb of two_state_copy is
  signal clk : std_ulogic := '0';
  signal n_ok, n_chain, n_pin, n_forced : natural;
  signal pin : std_ulogic_vector(3 downto 0) := "X1U1";
begin
  dut : entity work.two_state_copy_dut port map (clk, pin, n_ok, n_chain, n_pin, n_forced);
  process
  begin
    << signal .two_state_copy.dut.q_f : std_ulogic_vector(3 downto 0) >> <= force "1UXX";
    for i in 1 to 4 loop
      clk <= '1';
      wait for 5 ns;
      clk <= '0';
      wait for 5 ns;
    end loop;
    report "ok=" & integer'image(n_ok) & " chain=" & integer'image(n_chain) & " pin="
      & integer'image(n_pin) & " forced=" & integer'image(n_forced);
    wait;
  end process;
end architecture;
