-- --two-state: a concurrent copy, gate, conditional or expression of signals that hold only 0 and
-- 1 (a register, another such copy) with literals 0 and 1 runs in the kernel; one that reads a
-- port the testbench feeds or a forced signal, has a metavalue literal, or compares with 'H' keeps
-- its lowered code, which maps what it reads ('1' and 'H' are 1, anything else 0). `ones` counts
-- the elements read as 1, and those read as 0 in hundreds.
library ieee;
use ieee.std_logic_1164.all;

entity cleancopy_dut is
  port (
    clk : in std_ulogic;
    pin : in std_ulogic_vector(3 downto 0);
    n : out integer_vector(0 to 10));
end entity;

architecture rtl of cleancopy_dut is
  signal q, q_f : std_ulogic_vector(3 downto 0);
  signal c_ok, c_chain, c_pin, c_forced : std_ulogic_vector(3 downto 0);
  signal g_ok, g_pin, m_ok, m_lit, m_h, p_ok, p_pin : std_ulogic_vector(3 downto 0);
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
  g_ok <= q and c_chain;
  g_pin <= q or pin;
  m_ok <= q when q(0) = '1' else c_chain;
  m_lit <= q when q(0) = '1' else "X0X1";
  m_h <= q when q(1) = 'H' else "0011";
  p_ok <= (q and c_ok) or not c_chain when q(0) = '1' else q xor c_ok;
  p_pin <= (q and pin) or not c_chain when q(0) = '1' else q xor c_ok;
  process (clk)
    variable c : integer_vector(0 to 10) := (others => 0);
  begin
    if rising_edge(clk) then
      q <= not q(2 downto 0) & q(3);
      q_f <= q;
      c := (c(0) + ones(c_ok), c(1) + ones(c_chain), c(2) + ones(c_pin), c(3) + ones(c_forced),
        c(4) + ones(g_ok), c(5) + ones(g_pin), c(6) + ones(m_ok), c(7) + ones(m_lit),
        c(8) + ones(m_h), c(9) + ones(p_ok), c(10) + ones(p_pin));
      n <= c;
    end if;
  end process;
end architecture;

library ieee;
use ieee.std_logic_1164.all;

entity cleancopy is
end entity;

architecture tb of cleancopy is
  signal clk : std_ulogic := '0';
  signal n : integer_vector(0 to 10);
  signal pin : std_ulogic_vector(3 downto 0) := "X1U1";
begin
  dut : entity work.cleancopy_dut port map (clk, pin, n);
  process
  begin
    << signal .cleancopy.dut.q_f : std_ulogic_vector(3 downto 0) >> <= force "1UXX";
    for i in 1 to 6 loop
      clk <= '1';
      wait for 5 ns;
      clk <= '0';
      wait for 5 ns;
    end loop;
    report "ok=" & integer'image(n(0)) & " chain=" & integer'image(n(1)) & " pin="
      & integer'image(n(2)) & " forced=" & integer'image(n(3)) & " gate=" & integer'image(n(4))
      & " gpin=" & integer'image(n(5)) & " mux=" & integer'image(n(6)) & " mlit="
      & integer'image(n(7)) & " mh=" & integer'image(n(8)) & " prog=" & integer'image(n(9))
      & " ppin=" & integer'image(n(10));
    wait;
  end process;
end architecture;
