-- Cycle mode: guards over input spans of every length (`codegen::Env::guard`). `pb` reads `big`
-- of W elements, one span (up to 16 words compared word by word, longer ones in a loop); `ps`
-- reads `s1`, `s2` and `s3`, apart in the image (three spans: `pp` reads the words between). At
-- an edge a bit of the first, a middle or the last word of an input flips, and flips back at the
-- next edge: a guard whose copy missed the first change would see its old value again. `s1` and
-- `s3` flip together and `s3` flips back alone: the copy of every span after the first that
-- differed. Neither guard sees 16 changes in a row, so both keep comparing. `pz` reads `s4`,
-- which changes at every edge: after 16 runs that do not skip its guard stops comparing for 256
-- runs, and the first compare after that pause sees the value its copy holds from before it,
-- which its last run did not. `mon`, outside, prints the outputs after every edge.
library ieee;
use ieee.std_logic_1164.all;
entity cycle_guardspan is
end entity;
architecture a of cycle_guardspan is
  signal clk, done : std_ulogic := '0';
  signal big : std_ulogic_vector(W - 1 downto 0) := (others => '0');
  signal pad1 : std_ulogic_vector(511 downto 0) := (others => '0');
  signal s1 : std_ulogic_vector(7 downto 0) := x"00";
  signal pad2 : std_ulogic_vector(511 downto 0) := (others => '0');
  signal s2 : std_ulogic_vector(127 downto 0) := (others => '0');
  signal pad3 : std_ulogic_vector(511 downto 0) := (others => '0');
  signal s3 : std_ulogic_vector(64 downto 0) := (others => '0');
  signal s4, oz : std_ulogic_vector(7 downto 0) := x"00";
  signal ob, op : std_ulogic := '0';
  signal os : std_ulogic_vector(9 downto 0) := (others => '0');
begin
  pb : process (big)
  begin
    ob <= xor big;
  end process;

  ps : process (s1, s2, s3)
  begin
    os <= s1 & (xor s2) & (xor s3);
  end process;

  pz : process (s4)
  begin
    oz <= s4;
  end process;

  pp : process (pad1, pad2, pad3)
  begin
    op <= (xor pad1) xor (xor pad2) xor (xor pad3);
  end process;

  gen : process
  begin
    for i in 1 to 340 loop
      clk <= '1';
      wait for 5 ns;
      clk <= '0';
      wait for 5 ns;
    end loop;
    done <= '1';
    wait;
  end process;

  stim : process
    -- At the next edge plus 2 ns.
    procedure next_edge is
    begin
      wait until rising_edge(clk);
      wait for 2 ns;
    end procedure;
  begin
    for k in 0 to 2 loop
      next_edge;
      big(k * (W - 1) / 2) <= not big(k * (W - 1) / 2);
      next_edge;
      big(k * (W - 1) / 2) <= not big(k * (W - 1) / 2);
    end loop;
    next_edge;
    s1(7) <= '1';
    next_edge;
    s1(7) <= '0';
    for k in 0 to 1 loop
      next_edge;
      s2(k * 127) <= not s2(k * 127);
      next_edge;
      s2(k * 127) <= not s2(k * 127);
    end loop;
    next_edge;
    s3(64) <= '1';
    next_edge;
    s3(64) <= '0';
    next_edge;
    s1(0) <= '1';
    s3(0) <= '1';
    next_edge;
    s3(0) <= '0';
    next_edge;
    s1(0) <= '0';
    wait;
  end process;

  -- Two values in turn; in between, one other value and the two values in the other order, so
  -- the compare after the pause sees the value of the copy made before it.
  stim4 : process
  begin
    for i in 1 to 300 loop
      wait until rising_edge(clk);
      wait for 2 ns;
      if i = 150 then
        s4 <= x"e7";
      elsif (i mod 2 = 0) = (i < 150) then
        s4 <= x"3c";
      else
        s4 <= x"81";
      end if;
    end loop;
    wait;
  end process;

  mon : process
  begin
    while done = '0' loop
      wait until rising_edge(clk);
      wait for 1 ns;
      report "t=" & time'image(now) & " ob=" & std_ulogic'image(ob) & " os=" & to_hstring(os)
        & " op=" & std_ulogic'image(op) & " oz=" & to_hstring(oz);
    end loop;
    wait;
  end process;
end architecture;
