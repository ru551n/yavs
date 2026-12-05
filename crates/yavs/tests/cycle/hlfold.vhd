-- `--two-state`: a comparison of a constant or generic with an 'L', 'H' or metavalue literal,
-- which analysis or elaboration could fold with nine values, gives what two-state code gives
-- (A65, A74): concurrent and in a process, in both modes.
library ieee;
use ieee.std_logic_1164.all;

entity hlfold_dut is
  generic (G : std_logic := '1'; GX : std_logic := 'X');
  port (clk : in std_logic; o, p : out std_logic_vector(5 downto 0));
end entity;

architecture rtl of hlfold_dut is
  constant C1 : std_logic := '1';
  constant CX : std_logic := 'X';
  constant CV : std_logic_vector(1 downto 0) := "10";
  signal u : std_logic := '0';
begin
  process (clk) begin
    if rising_edge(clk) then u <= not u; end if;
  end process;
  o(0) <= u when C1 = 'H' else '0';
  o(1) <= u when G = 'H' else '0';
  o(2) <= u when CV = "HL" else '0';
  o(3) <= u when C1 /= 'H' else '0';
  o(4) <= u when CX = 'X' else '0';
  o(5) <= u when GX = 'X' else '0';
  process (u) begin
    if C1 = 'H' then p(0) <= u; else p(0) <= '0'; end if;
    if G = 'H' then p(1) <= u; else p(1) <= '0'; end if;
    if CV = "HL" then p(2) <= u; else p(2) <= '0'; end if;
    if C1 /= 'H' then p(3) <= u; else p(3) <= '0'; end if;
    if CX = 'X' then p(4) <= u; else p(4) <= '0'; end if;
    if GX = 'X' then p(5) <= u; else p(5) <= '0'; end if;
  end process;
end architecture;

library ieee;
use ieee.std_logic_1164.all;

entity hlfold is
end entity;

architecture tb of hlfold is
  signal clk : std_logic := '0';
  signal o, p : std_logic_vector(5 downto 0);
begin
  dut : entity work.hlfold_dut port map (clk, o, p);
  process
    type cnt_t is array (0 to 11) of natural;
    variable c : cnt_t := (others => 0);
    variable line : string(1 to 64);
    variable n : natural := 1;
  begin
    for i in 1 to 16 loop
      clk <= '1'; wait for 5 ns;
      clk <= '0'; wait for 5 ns;
      for k in 0 to 5 loop
        if o(k) = '1' then c(k) := c(k) + 1; end if;
        if p(k) = '1' then c(k + 6) := c(k + 6) + 1; end if;
      end loop;
    end loop;
    for k in c'range loop
      line(n) := character'val(character'pos('a') + c(k) / 4);
      n := n + 1;
    end loop;
    report "o=" & line(1 to 6) & " p=" & line(7 to 12);
    wait;
  end process;
end architecture;
