-- `--two-state`: an 'L' or 'H' literal compared with a two-state value is '0' or '1' (A65), in
-- `=`, `/=`, `?=`, `?/=`, `case` and selected assignments, scalar, element and vector, in a
-- function of the architecture, a named constant, and at widths 1, 63, 64, 65 and 128.
library ieee;
use ieee.std_logic_1164.all;
use ieee.numeric_std.all;

entity hlcmp_w is
  generic (W : positive);
  port (clk : in std_logic; c : out std_logic_vector(1 downto 0));
end entity;

architecture rtl of hlcmp_w is
  signal v : std_logic_vector(W - 1 downto 0) := (others => '0');
begin
  process (clk) begin
    if rising_edge(clk) then v <= not v; end if;
  end process;
  c(0) <= '1' when v = (v'range => 'H') else '0';
  c(1) <= '1' when v(v'left) /= 'L' and v(0) = 'H' else '0';
end architecture;

library ieee;
use ieee.std_logic_1164.all;
use ieee.numeric_std.all;

entity hlcmp_dut is
  port (clk : in std_logic; o : out std_logic_vector(18 downto 0));
end entity;

architecture rtl of hlcmp_dut is
  signal q : std_logic_vector(1 downto 0) := "00";
  signal u : std_ulogic := '0';
  signal r2 : std_logic;
  signal w : std_ulogic_vector(1 downto 0) := "00";
  constant CH : std_logic := 'H';
  function f_l(x : std_ulogic) return std_ulogic is
  begin
    if x = 'L' then return '1'; else return '0'; end if;
  end function;
begin
  process (clk) begin
    if rising_edge(clk) then
      q <= q(0) & not q(1);
      u <= not u;
      r2 <= r2;
      w <= w(0) & not w(1);
    end if;
  end process;
  o(0) <= '1' when q(1) = 'H' else '0';
  o(1) <= '1' when q(0) = 'L' else '0';
  o(2) <= '1' when u = 'H' else '0';
  o(3) <= '1' when u /= 'L' else '0';
  o(4) <= '1' when q = "HL" else '0';
  o(5) <= f_l(u);
  o(6) <= '1' when q(0) /= 'H' else '0';
  with q select o(7) <= '1' when "LH", '0' when others;
  process (q, u) begin
    case u is
      when 'H' => o(8) <= '1';
      when others => o(8) <= '0';
    end case;
    case q is
      when "HH" => o(9) <= '1';
      when others => o(9) <= '0';
    end case;
    case q is
      when "HH" => o(18) <= '1';
      when "11" => o(18) <= '0';
      when others => o(18) <= '0';
    end case;
  end process;
  o(10) <= '1' when q(1) = 'H' and q(0) = 'L' else '0';
  o(11) <= '1' when std_match(q, "H-") else '0';
  o(12) <= q(1) ?= 'H';
  o(13) <= u ?/= 'L';
  process (u) begin
    case u is
      when 'H' => o(14) <= '1';
      when '1' => o(14) <= '0';
      when others => o(14) <= '0';
    end case;
  end process;
  o(15) <= '1' when q(1) = CH else '0';
  o(16) <= '1' when q = "HX" or r2 = 'H' else '0';
  o(17) <= '1' when w = "LH" else '0';
end architecture;

library ieee;
use ieee.std_logic_1164.all;

entity hlcmp is
end entity;

architecture tb of hlcmp is
  type widths_t is array (0 to 4) of positive;
  constant WS : widths_t := (1, 63, 64, 65, 128);
  type cw_t is array (0 to 4) of std_logic_vector(1 downto 0);
  signal clk : std_logic := '0';
  signal o : std_logic_vector(18 downto 0);
  signal cw : cw_t;
  signal t : std_logic := 'H';
begin
  dut : entity work.hlcmp_dut port map (clk, o);
  g : for i in WS'range generate
    wd : entity work.hlcmp_w generic map (WS(i)) port map (clk, cw(i));
  end generate;
  process
    type cnt_t is array (0 to 18) of natural;
    variable c : cnt_t := (others => 0);
    type cwn_t is array (0 to 9) of natural;
    variable n : cwn_t := (others => 0);
    variable top : natural := 0;
    variable line : string(1 to 200);
    variable p : natural;
    procedure put(s : string) is
    begin
      line(p to p + s'length - 1) := s;
      p := p + s'length;
    end procedure;
  begin
    for i in 1 to 16 loop
      clk <= '1'; wait for 5 ns;
      clk <= '0'; wait for 5 ns;
      for k in c'range loop
        if o(k) = '1' then c(k) := c(k) + 1; end if;
      end loop;
      for k in WS'range loop
        if cw(k)(0) = '1' then n(2 * k) := n(2 * k) + 1; end if;
        if cw(k)(1) = '1' then n(2 * k + 1) := n(2 * k + 1) + 1; end if;
      end loop;
      if t = 'H' then top := top + 1; end if;
    end loop;
    p := 1;
    put("o=");
    for k in c'range loop
      put(integer'image(c(k)) & ",");
    end loop;
    put(" w=");
    for k in n'range loop
      put(integer'image(n(k)) & ",");
    end loop;
    report line(1 to p - 1) & " top=" & integer'image(top);
    wait;
  end process;
end architecture;
