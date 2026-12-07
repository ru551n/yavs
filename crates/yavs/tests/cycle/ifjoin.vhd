-- Cycle mode: words kept in registers across `if`s (`Gen::if_join`): variables changed before an
-- `if` and in one branch only, nested `if`s whose branches write different words, an element
-- written at a run-time index inside a nested branch, registers assigned in some branches and
-- read back through a variable, clocked variables read before and after an `if` whose else
-- branch alone or then branch alone changes them.
library ieee;
use ieee.std_logic_1164.all;
use ieee.numeric_std.all;
entity cycle_ifjoin is
  generic (W : positive := 8);
end entity;
architecture a of cycle_ifjoin is
  type arr_t is array (0 to 3) of std_ulogic_vector(W - 1 downto 0);
  signal clk : std_ulogic := '0';
  signal sel : std_ulogic_vector(2 downto 0) := (others => '0');
  signal idx : integer range 0 to 3 := 0;
  signal a, b : std_ulogic_vector(W - 1 downto 0) := (others => '0');
  signal q, r, s : std_ulogic_vector(W - 1 downto 0);
  signal reg1, reg2, reg3, reg4, reg5, reg6 : std_ulogic_vector(W - 1 downto 0) := (others => '0');
  signal cnt : unsigned(W - 1 downto 0) := (others => '0');
begin
  clk <= not clk after 5 ns;

  comb : process (all)
    variable t, u : std_ulogic_vector(W - 1 downto 0);
    variable arr : arr_t;
  begin
    t := a xor b;
    u := b;
    arr := (others => a);
    if sel(0) = '1' then
      t := t and b;
      if sel(1) = '1' then
        u := not u;
        arr(idx) := t;
      else
        t := not t;
      end if;
    elsif sel(2) = '1' then
      u := a;
    end if;
    q <= t;
    r <= u xor arr(idx);
    s <= arr(3 - idx);
  end process;

  regs : process (clk)
    variable v : std_ulogic_vector(W - 1 downto 0);
    variable acc, acc2 : std_ulogic_vector(W - 1 downto 0) := (others => '0');
  begin
    if rising_edge(clk) then
      -- `acc` read before the `if` and after it, changed in the else branch only.
      reg4 <= acc;
      if sel(2) = '1' then
        reg4 <= a;
      else
        acc := acc xor a;
      end if;
      reg5 <= acc;
      -- `acc2` the same with the then branch alone changing it.
      reg6 <= acc2;
      if sel(0) = '1' then
        acc2 := acc2 xor b;
      end if;
      reg6 <= acc2 xor reg6;
      v := reg1;
      if sel(1) = '1' then
        reg1 <= a;
        reg2 <= reg2 xor b;
        if sel(2) = '1' then
          v := v or b;
        end if;
      elsif sel(0) = '1' then
        v := not v;
      end if;
      reg3 <= v;
      if sel = "101" then
        cnt <= cnt + 1;
      end if;
    end if;
  end process;

  stim : process
    variable n : natural := 1;
  begin
    for i in 0 to 39 loop
      wait until falling_edge(clk);
      report "q=" & to_hstring(q) & " r=" & to_hstring(r) & " s=" & to_hstring(s)
        & " r1=" & to_hstring(reg1) & " r2=" & to_hstring(reg2) & " r3=" & to_hstring(reg3)
        & " r4=" & to_hstring(reg4) & " r5=" & to_hstring(reg5) & " r6=" & to_hstring(reg6)
        & " c=" & to_hstring(cnt);
      n := (n * 13 + 7) mod 64;
      sel <= std_ulogic_vector(to_unsigned(n mod 8, 3));
      idx <= (n / 8) mod 4;
      a <= not a(W - 2 downto 0) & a(W - 1) when W > 1 else not a;
      b <= b(W - 2 downto 0) & a(0) when W > 1 else a;
    end loop;
    std.env.finish;
  end process;
end architecture;
