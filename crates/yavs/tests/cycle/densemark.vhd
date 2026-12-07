-- Cycle mode: a settle of many steps whose mark at an edge holds most of them (the registers reach
-- the chains `g`; the testbench's `t`, read at the next edge, alone the chains `h`) runs the marked
-- steps and those without members, found by their bits, as a sparse mark does.
library ieee;
use ieee.std_logic_1164.all;
use ieee.numeric_std.all;

entity cycle_densemark is
  generic (W : positive := 64; NG : positive := 48; NH : positive := 8);
end entity;

architecture a of cycle_densemark is
  type vecs is array (natural range <>) of std_ulogic_vector(W - 1 downto 0);
  signal clk : std_ulogic := '0';
  signal t : std_ulogic_vector(W - 1 downto 0) := (others => '0');
  signal r0, r1 : unsigned(W - 1 downto 0) := (others => '0');
  signal g : vecs(0 to NG);
  signal h : vecs(0 to NH);
begin
  clk <= not clk after 5 ns;

  regs : process (clk)
  begin
    if rising_edge(clk) then
      r0 <= r0 + 1;
      r1 <= r1 + unsigned(g(NG)) + unsigned(h(NH)) + 3;
    end if;
  end process;

  g(0) <= std_ulogic_vector(r0) xor std_ulogic_vector(r1);
  gs : for k in 1 to NG generate
    p : process (all)
      variable v : std_ulogic_vector(W - 1 downto 0);
    begin
      for b in 0 to W - 1 loop
        v(b) := g(k - 1)(b) xor (g(k - 1)((b + k) mod W) and std_ulogic(r0(b)));
      end loop;
      g(k) <= v;
    end process;
  end generate;

  h(0) <= t;
  hs : for k in 1 to NH generate
    p : process (all)
      variable v : std_ulogic_vector(W - 1 downto 0);
    begin
      for b in 0 to W - 1 loop
        v(b) := h(k - 1)(b) xor h(k - 1)((b + k) mod W);
      end loop;
      h(k) <= v;
    end process;
  end generate;

  stim : process
  begin
    for i in 0 to 23 loop
      wait until falling_edge(clk);
      if i mod 7 = 3 then
        t <= std_ulogic_vector(to_unsigned(i * 37, W));
      end if;
      report "r0=" & to_hstring(r0) & " r1=" & to_hstring(r1) & " g=" & to_hstring(g(NG));
    end loop;
    std.env.finish;
  end process;
end architecture;
