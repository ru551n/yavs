-- numeric_std + - * on operands of up to 64 elements with a metavalue (every form): the result is
-- all X with no report, from the one-word path. tests/perf.rs bounds their general paths at 0.
library ieee;
use ieee.std_logic_1164.all;
use ieee.numeric_std.all;
entity ieee_meta is
end;
architecture a of ieee_meta is
begin
  process
    variable a : unsigned(7 downto 0) := "0101U010";
    variable b : unsigned(63 downto 0) := (others => '1');
    variable sa : signed(0 to 62) := (others => '0');
    variable sb : signed(7 downto 0) := "X1100110";
    variable r8 : unsigned(7 downto 0);
    variable r64 : unsigned(63 downto 0);
    variable s63 : signed(62 downto 0);
    variable s8 : signed(7 downto 0);
    variable p16 : unsigned(15 downto 0);
    variable q16 : signed(15 downto 0);
    variable n : integer := 0;
    procedure count(x : std_ulogic_vector) is
    begin
      for i in x'range loop
        if x(i) = 'X' then n := n + 1; end if;
      end loop;
    end procedure;
  begin
    sa(30) := 'W';
    b(63) := 'Z';
    for k in 1 to 10 loop
      r8 := a + "00000001"; count(std_ulogic_vector(r8));
      r8 := "00000001" - a; count(std_ulogic_vector(r8));
      r8 := a + k; count(std_ulogic_vector(r8));
      r8 := k - a; count(std_ulogic_vector(r8));
      r64 := b + a; count(std_ulogic_vector(r64));
      s63 := sa - sb; count(std_ulogic_vector(s63));
      s8 := sb + (-k); count(std_ulogic_vector(s8));
      s8 := (-k) - sb; count(std_ulogic_vector(s8));
      p16 := a * a; count(std_ulogic_vector(p16));
      q16(11 downto 0) := sb * "0011"; count(std_ulogic_vector(q16(11 downto 0)));
      p16 := a * k; count(std_ulogic_vector(p16));
      q16 := k * sb; count(std_ulogic_vector(q16));
    end loop;
    report "sum=" & integer'image(n);
    wait;
  end process;
end architecture;
