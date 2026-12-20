//! A native frame's `Deref` of a handle value an earlier `Deref` found reuses that object
//! (`Gen::deref`, `clift_deref_reused_sites`): the result equals the interpreter's on a list walk,
//! and wherever the object may be gone or another one is meant (a deallocation through an alias,
//! a call that deallocates, the variable assigned another object, a wait, a loop's next iteration)
//! the compiled run reports or computes what the interpreter does.
#![cfg(feature = "clift")]

mod common;
use common::tempdir;

use std::path::Path;
use std::process::Command;

const DESIGN: &str = r#"
package lists is
  type node;
  type node_ptr is access node;
  type node is record
    a    : integer;
    b    : integer;
    nxt : node_ptr;
  end record;
  procedure walk(variable head : in node_ptr; variable s : out integer);
  procedure free_alias(variable p : inout node_ptr; variable s : out integer);
  procedure free_call(variable p : inout node_ptr; variable s : out integer);
  procedure reassigned(variable p, r : inout node_ptr; variable s : out integer);
  procedure walk_free(variable head : inout node_ptr; variable s : out integer);
  procedure walk_stale(variable head : inout node_ptr; variable s : out integer);
end package;

package body lists is
  -- Three fields of one node per iteration, as a queue search does.
  procedure walk(variable head : in node_ptr; variable s : out integer) is
    variable p : node_ptr := head;
    variable acc : integer := 0;
  begin
    while p /= null loop
      if p.a = -1 then
        exit;
      end if;
      acc := (acc * 7 + p.a + p.b) mod 1000003;
      p := p.nxt;
    end loop;
    s := acc;
  end procedure;

  -- The object is deallocated through another access variable: the second read is an error.
  procedure free_alias(variable p : inout node_ptr; variable s : out integer) is
    variable q : node_ptr;
  begin
    q := p;
    s := p.a;
    deallocate(q);
    s := s + p.b;
  end procedure;

  procedure drop(variable q : inout node_ptr) is
  begin
    deallocate(q);
  end procedure;

  -- A call deallocates it: the same.
  procedure free_call(variable p : inout node_ptr; variable s : out integer) is
    variable q : node_ptr;
  begin
    q := p;
    s := p.a;
    drop(q);
    s := s + p.b;
  end procedure;

  -- The variable designates another object between the reads.
  procedure reassigned(variable p, r : inout node_ptr; variable s : out integer) is
  begin
    s := p.a + p.b;
    p := r;
    s := s * 1000 + p.a + p.b;
  end procedure;

  -- Each iteration deallocates the node it read and goes on with the next.
  procedure walk_free(variable head : inout node_ptr; variable s : out integer) is
    variable q : node_ptr;
    variable acc : integer := 0;
  begin
    while head /= null loop
      acc := (acc * 7 + head.a + head.b) mod 1000003;
      q := head;
      head := head.nxt;
      deallocate(q);
    end loop;
    s := acc;
  end procedure;

  -- The first node is read before the loop and deallocated at the end of the first iteration,
  -- through an alias, while the variable keeps its value: the second iteration's read is an error.
  procedure walk_stale(variable head : inout node_ptr; variable s : out integer) is
    variable q : node_ptr;
    variable acc : integer := 0;
  begin
    acc := head.a;
    for i in 1 to 3 loop
      acc := acc + head.a + head.b;
      q := head;
      deallocate(q);
    end loop;
    s := acc;
  end procedure;
end package body;

use work.lists.all;
entity top is
  generic (c : natural := 0);
end entity;

architecture a of top is
begin
  process
    variable head, p, r : node_ptr;
    variable s, t : integer := 0;
  begin
    for k in 1 to 200 loop
      head := null;
      for i in 1 to 50 loop
        head := new node'(a => i * k mod 97, b => i + k, nxt => head);
      end loop;
      case c is
        when 0 =>
          walk(head, s);
          t := (t + s) mod 1000003;
        when 1 =>
          if k = 150 then
            free_alias(head, s);
          end if;
        when 2 =>
          if k = 150 then
            free_call(head, s);
          end if;
        when 3 =>
          r := head.nxt;
          reassigned(head, r, s);
          t := (t + s) mod 1000003;
        when 4 =>
          walk_free(head, s);
          t := (t + s) mod 1000003;
        when 5 =>
          if k = 150 then
            walk_stale(head, s);
          end if;
        when others =>
          -- A wait between two reads of one node, in the process itself.
          p := head;
          s := p.a;
          wait for 1 ns;
          s := s + p.b;
          t := (t + s) mod 1000003;
      end case;
    end loop;
    report "sum " & integer'image(t);
    wait;
  end process;
end architecture;
"#;

fn yavs(dir: &Path, env: &[(&str, &str)], args: &[&str]) -> (i32, String, String) {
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

/// The counter line of `YAVS_COUNTERS` output dropped: the rest must match the interpreter.
fn without_counters(s: &str) -> String {
    s.lines()
        .filter(|l| !l.starts_with("counters: "))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn deref_reuse_matches_the_interpreter() {
    let d = tempdir("clift_deref_reuse");
    std::fs::write(d.join("t.vhd"), DESIGN).expect("write");
    let work = format!("work:{}", d.join("lib").display());
    let a = yavs(
        &d,
        &[],
        &["analyze", "--std=2008", "--work", &work, "t.vhd"],
    );
    assert_eq!(a.0, 0, "{}", a.2);
    let run = |tier: &[&str], case: u32| {
        let g = format!("-gc={case}");
        let mut args = vec!["run", "--std=2008", "--no-cache", "--work", &work];
        args.extend(tier);
        args.extend(["top", g.as_str()]);
        yavs(&d, &[("YAVS_COUNTERS", "1")], &args)
    };
    let reused = |e: &str| {
        e.lines()
            .find_map(|l| l.strip_prefix("counters: clift_deref_reused_sites="))
            .expect("the counter")
            .parse::<u64>()
            .expect("a number")
    };
    for case in 0..=6 {
        let interp = run(&["--tier=interp"], case);
        let errs = [1, 2, 5].contains(&case);
        assert_eq!(interp.0 != 0, errs, "case {case}: {}", interp.2);
        for tier in [
            &["--tier=clift"][..],
            &["--tier=auto", "--tier-heat=1,0,0"][..],
        ] {
            let got = run(tier, case);
            assert_eq!(
                (interp.0, interp.1.as_str(), without_counters(&interp.2)),
                (got.0, got.1.as_str(), without_counters(&got.2)),
                "case {case} {tier:?}"
            );
            // The walk reuses: the rows below would pass without the reuse too.
            if case == 0 && tier[0] == "--tier=clift" {
                assert!(reused(&got.2) > 0, "case 0 {tier:?}: no Deref reused");
            }
        }
    }
}

/// The mutation test: reusing an object whatever ran since reads freed nodes where the interpreter
/// reports the access, and taking a handle loaded from the same variable as the same object
/// reads the node it designated before.
#[test]
fn deref_reuse_mutants_are_caught() {
    if !cfg!(debug_assertions) {
        return;
    }
    let d = tempdir("clift_deref_mutant");
    std::fs::write(d.join("t.vhd"), DESIGN).expect("write");
    let work = format!("work:{}", d.join("lib").display());
    let a = yavs(
        &d,
        &[],
        &["analyze", "--std=2008", "--work", &work, "t.vhd"],
    );
    assert_eq!(a.0, 0, "{}", a.2);
    let run = |tier: &str, case: u32, env: &[(&str, &str)]| {
        let g = format!("-gc={case}");
        let args = [
            "run",
            "--std=2008",
            "--no-cache",
            "--work",
            &work,
            tier,
            "top",
            &g,
        ];
        yavs(&d, env, &args)
    };
    for (mutant, cases) in [("stale", &[1, 2, 5][..]), ("nocmp", &[3][..])] {
        for &case in cases {
            let interp = run("--tier=interp", case, &[]);
            let got = run("--tier=clift", case, &[("YAVS_CLIFT_DEREF_MUTANT", mutant)]);
            assert_ne!(
                (interp.0, &interp.1, &interp.2),
                (got.0, &got.1, &got.2),
                "{mutant} case {case}: not caught"
            );
        }
    }
}
