-- A pure function that scans a constant table in a loop (an instruction decoder of a trace), called
-- with a few repeating arguments: its calls come from the memo of pure calls, so it stays a call,
-- not inlined, which would run its loop at every call. Under --two-state --init-x=1 its table
-- reads need no map, which made it small enough to inline.
library ieee;
use ieee.std_logic_1164.all;
use ieee.numeric_std.all;
entity memo_scan is
end entity;
architecture a of memo_scan is
  function match_f(input : std_ulogic_vector; pattern : std_ulogic_vector) return boolean is
    variable ok : boolean;
  begin
    if input'length /= pattern'length then
      return false;
    end if;
    ok := true;
    for i in input'length - 1 downto 0 loop
      if pattern(i) = '1' or pattern(i) = '0' then
        ok := ok and boolean(pattern(i) = input(i));
      end if;
    end loop;
    return ok;
  end function;
  type ent_t is record
    machine : std_ulogic_vector(7 downto 0);
    name : string(1 to 4);
  end record;
  type tab_t is array (0 to 7) of ent_t;
  constant tab : tab_t := (("----0001", "add "), ("----0010", "sub "), ("---1----", "and "),
                           ("--1-----", "or  "), ("-1------", "xor "), ("1-------", "not "),
                           ("0000----", "nop "), ("--------", "inv "));
  function decode(w : std_ulogic_vector(7 downto 0)) return string is
  begin
    for i in 0 to tab'length - 1 loop
      if match_f(w, tab(i).machine) then
        return tab(i).name;
      end if;
    end loop;
    return "fail";
  end function;
  signal clk : std_ulogic := '0';
  signal n : natural := 0;
begin
  process (clk)
    variable acc : natural := 0;
    variable k : natural := 0;
    variable s : string(1 to 4);
  begin
    if rising_edge(clk) then
      k := (k + 5) mod 6;
      s := decode(std_ulogic_vector(to_unsigned(64 * k + 2, 8)));
      acc := acc + character'pos(s(1));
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
