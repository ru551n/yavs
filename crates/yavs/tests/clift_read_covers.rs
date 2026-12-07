//! Compiled code leaves out the zeroing of a temporary that a signal read fills next
//! (`Gen::read_covers`): every way of the read must write all of its bytes, the bits past a logic
//! value's length zero. Reads of 1 to 65 elements and of a byte signal follow wider temporaries full
//! of metavalues (frame bytes the slots pass shares), with and without process copies (facts).
#![cfg(feature = "clift")]

mod common;
use common::tempdir;

use std::process::Command;

const DESIGN: &str = r#"
library ieee;
use ieee.std_logic_1164.all;
use ieee.numeric_std.all;
entity rc_top is end;
architecture a of rc_top is
  signal clk : std_ulogic := '0';
  signal k : natural := 0;
  signal w : std_ulogic_vector(127 downto 0) := (others => 'U');
  signal s1 : std_ulogic_vector(0 downto 0) := "0";
  signal s4 : std_ulogic_vector(3 downto 0) := "0101";
  signal s31 : std_ulogic_vector(30 downto 0) := (others => '1');
  signal s32 : std_ulogic_vector(31 downto 0) := (others => 'L');
  signal s33 : std_ulogic_vector(32 downto 0) := (others => 'H');
  signal s63 : std_ulogic_vector(62 downto 0) := (others => '0');
  signal s64 : std_ulogic_vector(63 downto 0) := (others => '1');
  signal s65 : std_ulogic_vector(64 downto 0) := (others => '0');
  signal b8 : bit_vector(7 downto 0) := x"5a";
  constant meta : std_ulogic_vector(0 to 8) := "UX01ZWLH-";
begin
  clk <= not clk after 5 ns when k < 40;
  process (clk)
  begin
    if rising_edge(clk) then
      k <= k + 1;
      for i in w'range loop
        w(i) <= meta((i + k) mod 9);
      end loop;
      s1 <= std_ulogic_vector(to_unsigned(k mod 2, 1));
      s4 <= std_ulogic_vector(to_unsigned(k mod 16, 4));
      s31 <= std_ulogic_vector(to_unsigned(k * 7919, 31));
      s32 <= std_ulogic_vector(to_unsigned(k * 104729, 32));
      s33 <= std_ulogic_vector(to_unsigned(k * 3, 33));
      s63 <= std_ulogic_vector(to_unsigned(k, 63)) xor (62 downto 0 => meta(k mod 9));
      s64 <= std_ulogic_vector(to_unsigned(k * 65537, 64));
      s65 <= std_ulogic_vector(to_unsigned(k, 65));
      b8 <= to_bitvector(std_ulogic_vector(to_unsigned(k * 37, 8)));
    end if;
  end process;
  process (clk)
    variable n : natural := 0;
  begin
    if falling_edge(clk) then
      -- Wide temporaries full of metavalues first, then the short reads.
      if (w xor w) = (w and w) then n := n + 1; end if;
      if w(63 downto 0) = (w(127 downto 64) or w(63 downto 0)) then n := n + 2; end if;
      if s1 = "1" then n := n + 3; end if;
      if s4 = "0101" then n := n + 5; end if;
      if s31 = (30 downto 0 => '0') then n := n + 7; end if;
      if s32 = x"0000_0000" then n := n + 11; end if;
      if s33(0) = '1' then n := n + 13; end if;
      if s63 = (62 downto 0 => 'X') then n := n + 17; end if;
      if s64 = (63 downto 0 => '0') then n := n + 19; end if;
      if s65 = (64 downto 0 => '0') then n := n + 23; end if;
      if b8 = x"5a" then n := n + 29; end if;
      report integer'image(k) & " n=" & integer'image(n) & " " & to_string(s1) & " " & to_string(s4)
        & " " & to_hstring(s31) & " " & to_hstring(s32) & " " & to_string(s33) & " " & to_string(s63)
        & " " & to_hstring(s64) & " " & to_hstring(s65) & " " & to_string(b8);
    end if;
  end process;
end;
"#;

fn yavs(dir: &std::path::Path, env: &[(&str, &str)], args: &[&str]) -> (i32, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_yavs"))
        .current_dir(dir)
        .envs(env.iter().copied())
        .args(["--color", "never"])
        .args(args)
        .output()
        .expect("run yavs");
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

#[test]
fn short_reads_after_wide_metavalue_temporaries_match_the_interpreter() {
    let d = tempdir("clift_read_covers");
    std::fs::write(d.join("rc.vhd"), DESIGN).expect("write");
    let work = format!("work:{}", d.join("lib").display());
    let a = yavs(
        &d,
        &[],
        &["analyze", "--std=2008", "--work", &work, "rc.vhd"],
    );
    assert_eq!(a.0, 0, "{}", a.2);
    let run = |tier: &str, env: &[(&str, &str)]| {
        let mut args = vec![
            "run",
            "--std=2008",
            "--work",
            &work,
            "--no-cache",
            "--threads",
            "1",
        ];
        args.extend(tier.split(' '));
        args.push("rc_top");
        yavs(&d, env, &args)
    };
    let want = run("--tier=interp", &[]);
    assert_eq!(want.0, 0, "{}", want.2);
    assert_eq!(want.1.matches(" n=").count(), 40, "{}", want.1);
    let got = run("--tier=clift", &[]);
    assert_eq!((got.0, &got.1), (0, &want.1), "{}", got.2);
    let spec = [("YAVS_SPEC_ALL", "1"), ("YAVS_SPEC_AFTER", "2")];
    let got = run("--tier=clift-auto --tier-heat=1,0,0", &spec);
    assert_eq!((got.0, &got.1), (0, &want.1), "{}", got.2);
}
