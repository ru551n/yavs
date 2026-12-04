-- Cycle mode: `if`s on one condition join in the members of a loop group too (`join_ifs` on loop
-- bodies). `p` and `q` are a loop group (`z` of `p` reads `y` of `q`, which reads `x` of `p`):
-- `x` is written bit by bit under `sel`, which joins; `z` under a variable that each branch
-- changes, and under conditions computed alike from other values, which must not join.
library ieee;
use ieee.std_logic_1164.all;

entity cycle_loopjoin is
  generic (W : positive := 8);
end entity;

architecture a of cycle_loopjoin is
  signal clk, sel, en, p1, p2 : std_ulogic := '0';
  signal a, x, y, z : std_ulogic_vector(W - 1 downto 0) := (others => '0');
  signal u, v : std_ulogic;
begin
  clk <= not clk after 5 ns;

  p : process (all)
    variable c, d, e : std_ulogic;
  begin
    x <= (others => '0');
    z <= (others => '0');
    for b in 0 to W - 1 loop
      if sel = '1' then
        x(b) <= a(b);
      end if;
    end loop;
    c := en;
    for b in 0 to W - 1 loop
      if c = '1' then
        z(b) <= not y(b);
        c := y(b) xor a(b);
      end if;
    end loop;
    d := p1;
    e := p2;
    u <= '0';
    v <= '0';
    d := d and y(0);
    if d = '1' then
      u <= '1';
    end if;
    e := e and y(0);
    if e = '1' then
      v <= '1';
    end if;
  end process;

  q : process (all)
  begin
    y <= x xor a;
  end process;

  stim : process
    variable n : natural := 0;
  begin
    for i in 0 to 23 loop
      wait until falling_edge(clk);
      report "x=" & to_hstring(x) & " y=" & to_hstring(y) & " z=" & to_hstring(z)
        & " u=" & std_ulogic'image(u) & " v=" & std_ulogic'image(v);
      n := (n * 5 + 3) mod 16;
      sel <= '1' when n mod 3 /= 0 else '0';
      en <= '1' when n mod 5 /= 1 else '0';
      p1 <= '1' when n mod 2 = 1 else '0';
      p2 <= '1' when n mod 4 = 2 else '0';
      a <= not a(W - 2 downto 0) & a(W - 1) when W > 1 else not a;
    end loop;
    std.env.finish;
  end process;
end architecture;
