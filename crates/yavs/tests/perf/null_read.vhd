-- A clocked process reads ports of zero width (user fields left at width 0) at every edge, in
-- instances whose widths are generics: compiled code reads such a null reference without the
-- signal callback. One instance has a width of 3 for contrast.
library ieee;
use ieee.std_logic_1164.all;
use ieee.numeric_std.all;
entity null_read_leaf is
  generic (W : natural);
  port (clk : in std_ulogic; u : in std_ulogic_vector(W - 1 downto 0); d : in unsigned(7 downto 0);
        q : out natural);
end;
architecture a of null_read_leaf is
begin
  process (clk)
    variable x : std_ulogic_vector(W - 1 downto 0);
    variable s : natural := 0;
  begin
    if rising_edge(clk) then
      x := u;
      s := (s + to_integer(d) + x'length + to_integer(unsigned(x & u & "1"))) mod 1000003;
      q <= s;
    end if;
  end process;
end;

library ieee;
use ieee.std_logic_1164.all;
use ieee.numeric_std.all;
entity null_read is
end;
architecture a of null_read is
  signal clk : std_ulogic := '0';
  signal d : unsigned(7 downto 0) := (others => '0');
  signal u0 : std_ulogic_vector(-1 downto 0);
  signal u3 : std_ulogic_vector(2 downto 0) := "101";
  signal q0, q1, q3 : natural;
begin
  i0 : entity work.null_read_leaf generic map (W => 0) port map (clk, u0, d, q0);
  i1 : entity work.null_read_leaf generic map (W => 0) port map (clk, u0, d, q1);
  i3 : entity work.null_read_leaf generic map (W => 3) port map (clk, u3, d, q3);
  process
  begin
    for k in 1 to 300 loop
      clk <= '1'; d <= d + 3; wait for 5 ns;
      clk <= '0'; wait for 5 ns;
    end loop;
    report "q=" & integer'image(q0) & " " & integer'image(q1) & " " & integer'image(q3);
    wait;
  end process;
end;
