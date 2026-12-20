-- Two timed models (a clock process with `wait for` and a counter) that wake together, as the
-- tWR/tRP clocks of SDRAM models do: committed in the batch loop (`timed_commits`).
library ieee; use ieee.std_logic_1164.all;
entity timed_models is end;
architecture a of timed_models is
  signal ca, cb : std_logic := '0';
  signal na, nb : natural := 0;
begin
  process begin
    for i in 1 to 50 loop
      ca <= '1'; wait for 1 ns; ca <= '0'; na <= na + 1; wait for 1 ns;
    end loop;
    wait;
  end process;
  process begin
    for i in 1 to 50 loop
      cb <= '1'; wait for 1 ns; cb <= '0'; nb <= nb + 2; wait for 1 ns;
    end loop;
    wait for 1 ns;
    report "n=" & natural'image(na) & "," & natural'image(nb);
    wait;
  end process;
end;
