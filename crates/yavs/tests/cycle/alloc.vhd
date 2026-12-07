-- A memory model below the top-level unit, outside the region (it computes with time), that
-- allocates its storage (`new mem_t`) and reads `a` (`W` replaced by a width). The logic feeding
-- `a` (`c`) stays in the event kernel for the model; logic it does not read (`d`) joins: the
-- allocator's default value reads no signal, so the scan follows the model's reads.
library ieee;
use ieee.std_logic_1164.all;
entity cycle_alloc_model is
  port (
    clk : in std_ulogic;
    a : in std_ulogic_vector(W - 1 downto 0);
    seen : out std_ulogic_vector(W - 1 downto 0) := (others => '0')
  );
end entity;
architecture sim of cycle_alloc_model is
begin
  store : process
    type mem_t is array (0 to 3) of std_ulogic_vector(W - 1 downto 0);
    type mem_p is access mem_t;
    type banks_t is array (0 to 1) of mem_p;
    variable m : banks_t;
    variable t : time := 0 ns;
  begin
    wait on clk;
    t := now;
    if m(0) = null then
      m(0) := new mem_t;
      m(0).all := (others => (others => '0'));
    end if;
    if rising_edge(clk) and t > 0 ns then
      m(0)(1) := m(0)(0);
      m(0)(0) := a;
      seen <= m(0)(1);
    end if;
  end process;
end architecture;

library ieee;
use ieee.std_logic_1164.all;
entity cycle_alloc is
end entity;
architecture t of cycle_alloc is
  signal clk : std_ulogic := '0';
  signal q, c, d, seen : std_ulogic_vector(W - 1 downto 0) := (others => '0');
begin
  reg : process (clk)
  begin
    if rising_edge(clk) then
      q <= not q(0) & q(W - 1 downto 1);
    end if;
  end process;
  c <= q xor (q(0) & q(W - 1 downto 1));
  d <= q or (q(0) & q(W - 1 downto 1));
  model : entity work.cycle_alloc_model port map (clk => clk, a => c, seen => seen);
  main : process
  begin
    for k in 1 to 24 loop
      clk <= not clk;
      wait for 500 ps;
      report "k=" & integer'image(k) & " seen=" & to_hstring(seen) & " d=" & to_hstring(d);
      wait for 500 ps;
    end loop;
    wait;
  end process;
end architecture;

-- The same model with an allocator whose constraint reads a signal (`len`): the scan does not
-- follow it, so the model may read every signal and `d` stays out too.
library ieee;
use ieee.std_logic_1164.all;
entity cycle_alloc_sig_model is
  port (
    clk : in std_ulogic;
    len : in integer range 1 to 3;
    seen : out integer := 0
  );
end entity;
architecture sim of cycle_alloc_sig_model is
begin
  store : process
    type vec_p is access std_ulogic_vector;
    type vecs_t is array (0 to 1) of vec_p;
    variable v : vecs_t;
    variable t : time := 0 ns;
  begin
    wait on clk;
    t := now;
    if rising_edge(clk) and t > 0 ns then
      deallocate(v(0));
      v(0) := new std_ulogic_vector(0 to len);
      seen <= v(0)'length;
    end if;
  end process;
end architecture;

library ieee;
use ieee.std_logic_1164.all;
entity cycle_alloc_sig is
end entity;
architecture t of cycle_alloc_sig is
  signal clk : std_ulogic := '0';
  signal q, d : std_ulogic_vector(W - 1 downto 0) := (others => '0');
  signal len : integer range 1 to 3 := 1;
  signal seen : integer := 0;
begin
  reg : process (clk)
  begin
    if rising_edge(clk) then
      q <= not q(0) & q(W - 1 downto 1);
    end if;
  end process;
  len <= 3 when q(0) = '1' else 2;
  d <= q or (q(0) & q(W - 1 downto 1));
  model : entity work.cycle_alloc_sig_model port map (clk => clk, len => len, seen => seen);
  main : process
  begin
    for k in 1 to 24 loop
      clk <= not clk;
      wait for 500 ps;
      report "k=" & integer'image(k) & " seen=" & integer'image(seen) & " d=" & to_hstring(d);
      wait for 500 ps;
    end loop;
    wait;
  end process;
end architecture;
