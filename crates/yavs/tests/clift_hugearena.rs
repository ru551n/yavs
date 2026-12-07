//! Code in the huge-page arena or without it, the results are the same: on a host that gives no
//! huge pages (process-wide THP off), with a limit on the address space (no reservation), with
//! the knob. Needs the `clift` feature and Linux for the two host conditions.
#![cfg(feature = "clift")]

mod common;
use common::tempdir;

use std::process::Command;

// Large enough for a chunk: a run past 256 KiB of code asks for a huge page.
fn source() -> String {
    let mut s = String::from(
        "entity huge is end;\narchitecture t of huge is\n  signal c : integer := 0;\nbegin\n",
    );
    for p in 0..400 {
        s += &format!(
            "  p{p}: process (c)\n    variable v : integer := {p};\n  begin\n    for i in 0 to 3 loop\n      if c mod 2 = i mod 2 then v := v + c * {p}; else v := v - i; end if;\n    end loop;\n    if c = 3 and {p} = 399 then report integer'image(v); end if;\n  end process;\n"
        );
    }
    s + "  c <= c + 1 after 1 ns when c < 3;\nend;\n"
}

fn output(mut c: Command) -> String {
    let o = c.output().expect("run");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr)
}

#[test]
fn same_result_with_and_without_huge_pages() {
    let d = tempdir("clift_hugearena");
    std::fs::write(d.join("h.vhd"), source()).expect("write");
    let work = format!("work:{}", d.join("lib").display());
    let a = Command::new(env!("CARGO_BIN_EXE_yavs"))
        .current_dir(&d)
        .args(["analyze", "--work", &work, "h.vhd"])
        .output()
        .expect("analyze");
    assert!(a.status.success(), "{}", String::from_utf8_lossy(&a.stderr));

    let args = [
        "--color",
        "never",
        "run",
        "--no-cache",
        "--tier=clift",
        "--work",
        &work,
        "huge",
    ];
    let yavs = env!("CARGO_BIN_EXE_yavs");
    let plain = || {
        let mut c = Command::new(yavs);
        c.current_dir(&d).args(args);
        c
    };
    let want = output(plain());
    assert!(want.contains("Note") || want.contains("note"), "{want}");

    let mut off = plain();
    off.env("YAVS_CLIFT_HUGE", "0");
    assert_eq!(output(off), want);

    #[cfg(target_os = "linux")]
    {
        // In the child, before exec: every huge page request of the process is refused
        // (PR_SET_THP_DISABLE), or the address space is limited (RLIMIT_AS: no reservation).
        for setup in [
            "import ctypes; ctypes.CDLL(None).prctl(41, 1, 0, 0, 0)",
            "import resource; resource.setrlimit(resource.RLIMIT_AS, (8 << 30, 8 << 30))",
        ] {
            let mut c = Command::new("python3");
            c.current_dir(&d)
                .arg("-Ic")
                .arg(format!(
                    "{setup}; import os, sys; os.execv(sys.argv[1], sys.argv[1:])"
                ))
                .arg(yavs)
                .args(args);
            assert_eq!(output(c), want, "{setup}");
        }
    }
}

const CALLS: &str = r#"
library ieee;
use ieee.std_logic_1164.all;
use ieee.numeric_std.all;
entity near is end;
architecture a of near is
  signal clk : std_ulogic := '0';
  signal k : natural := 0;
  signal v : std_ulogic_vector(70 downto 0) := (others => 'U');
  signal w : unsigned(15 downto 0) := (others => '0');
  function mix(x : unsigned; y : natural) return unsigned is
  begin
    return x + resize(to_unsigned(y, x'length) * 3, x'length);
  end;
begin
  clk <= not clk after 5 ns when k < 30;
  process (clk)
  begin
    if rising_edge(clk) then
      k <= k + 1;
      v <= v(69 downto 0) & std_ulogic'val(k mod 9);
      w <= mix(w, k);
    end if;
  end process;
  process (clk)
  begin
    if falling_edge(clk) then
      report integer'image(k) & " " & to_hstring(w) & " " & to_string(v(8 downto 0));
    end if;
  end process;
end;
"#;

/// Only Linux x86_64 has the code arena.
const ARENA: bool = cfg!(all(target_os = "linux", target_arch = "x86_64"));

/// (functions linked from the cache, functions compiled and stored) of a `--verbose` run.
fn cache_stats(err: &str) -> (usize, usize) {
    let l = err
        .lines()
        .find(|l| l.contains("linked from the compilation cache"))
        .unwrap_or_else(|| panic!("no cache note: {err}"));
    let n: Vec<usize> = l
        .split_whitespace()
        .filter_map(|w| w.parse().ok())
        .collect();
    (n[0], n[1])
}

/// Calls to the runtime are direct where the arena is near the executable and indirect where
/// `YAVS_CLIFT_FAR=1` puts it anywhere: freshly compiled code and code linked from the cache give
/// the interpreter's result.
#[test]
fn runtime_calls_near_and_far_compiled_and_cached() {
    let yavs = env!("CARGO_BIN_EXE_yavs");
    let d = tempdir("clift_near_calls");
    std::fs::write(d.join("n.vhd"), CALLS).expect("write");
    let run = |lib: &str, tier: &str, far: bool| {
        let mut c = Command::new(yavs);
        c.current_dir(&d)
            .env("YAVS_CLIFT_FAR", if far { "1" } else { "0" })
            .args(["--color", "never", "run", "--std=2008", "--verbose"])
            .arg(format!("--work=work:{lib}"))
            .args([tier, "near"]);
        let o = c.output().expect("run");
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(o.status.success(), "{err}");
        (String::from_utf8_lossy(&o.stdout).into_owned(), err)
    };
    for lib in ["lib_near", "lib_far"] {
        let a = Command::new(yavs)
            .current_dir(&d)
            .args([
                "analyze",
                "--std=2008",
                &format!("--work=work:{lib}"),
                "n.vhd",
            ])
            .output()
            .expect("analyze");
        assert!(a.status.success(), "{}", String::from_utf8_lossy(&a.stderr));
    }
    // (The note says how the code calls the runtime: directly when the arena is near.)
    let calls = |far: bool| {
        if far || !ARENA {
            "calls to the runtime indirect"
        } else {
            "calls to the runtime direct"
        }
    };
    let want = run("lib_near", "--tier=interp", false).0;
    assert_eq!(want.matches("Note").count(), 30, "{want}");
    // Each placement makes its own bodies (the call form is part of them): compiled, stored, then
    // linked from the cache, in either order in one library.
    for (lib, first) in [("lib_near", false), ("lib_far", true)] {
        for far in [first, !first] {
            let (got, err) = run(lib, "--tier=clift", far);
            assert_eq!(got, want, "compiled, far {far}");
            assert!(err.contains(calls(far)), "{err}");
            // (Without the arena both placements make the same bodies: the second one links.)
            let (_, stored) = cache_stats(&err);
            assert!(stored > 0 || (far != first && !ARENA), "{err}");
            let (got, err) = run(lib, "--tier=clift", far);
            assert_eq!(got, want, "linked, far {far}");
            assert!(err.contains(calls(far)), "{err}");
            assert_eq!(cache_stats(&err).1, 0, "{err}");
        }
    }
}
