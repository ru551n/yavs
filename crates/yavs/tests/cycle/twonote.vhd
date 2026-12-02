-- An input of the design under test that nothing drives keeps 'U' in the normal mode and reads
-- 0 under --two-state: the start-up line names it. With `drive` the signal has a driver.
library ieee; use ieee.std_logic_1164.all;
entity twonote_dut is
  port (clk, v : in std_logic; q : out std_logic);
end;
architecture a of twonote_dut is
begin
  process (clk) begin
    if rising_edge(clk) then
      if v = '1' then q <= '1'; else q <= '0'; end if;
    end if;
  end process;
end;

library ieee; use ieee.std_logic_1164.all;
entity twonote is
  generic (drive : boolean := false);
end;
architecture a of twonote is
  signal clk : std_logic := '0';
  signal v : std_logic;
  signal q : std_logic;
begin
  clk <= not clk after 5 ns when now < 30 ns else clk;
  g : if drive generate
    v <= '1';
  end generate;
  dut : entity work.twonote_dut port map (clk, v, q);
  chk : process begin
    wait for 40 ns;
    report "q=" & std_logic'image(q);
    wait;
  end process;
end;
