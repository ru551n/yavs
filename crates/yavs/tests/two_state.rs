//! `--two-state` in the event kernel: the design below the top-level unit holds only `0` and `1`
//! (what it reads from the testbench mapped, its literals and start values given), the testbench
//! keeps the nine values. The same results on every tier, at four threads, from a warm cache and
//! under `--cycle --two-state`.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::tempdir;

fn yavs(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_yavs"))
        .current_dir(dir)
        .env("YAVS_STD_CACHE", "off")
        // Every logic operand of two-state code checked to be 0 or 1.
        .env("YAVS_TWO_CHECK", "1")
        .args(["--color", "never"])
        .args(args)
        .output()
        .expect("run yavs")
}

fn analyze(dir: &Path, name: &str) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/cycle")
        .join(name);
    let o = yavs(
        dir,
        &[
            "analyze",
            "--std=2008",
            "--work=work:lib",
            src.to_str().unwrap(),
        ],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

/// The tiers of this build, with one thread and with four.
fn tiers() -> Vec<Vec<&'static str>> {
    let mut t = vec![
        vec!["--tier=interp"],
        vec!["--tier=interp", "--threads", "4"],
    ];
    if cfg!(feature = "clift") {
        t.push(vec!["--tier=auto"]);
        t.push(vec!["--tier=clift"]);
    }
    t
}

/// The `W=...` notes of a run, sorted by width, and its standard error.
fn notes(dir: &Path, flags: &[&str], top: &str) -> (Vec<String>, String) {
    let mut args = vec!["run", "--work=work:lib"];
    args.extend(flags);
    args.push(top);
    let o = yavs(dir, &args);
    let err = String::from_utf8_lossy(&o.stderr).into_owned();
    assert!(o.status.success(), "{flags:?}: {err}");
    let mut lines: Vec<String> = String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter_map(|l| l.split_once(": W=").map(|(_, r)| format!("W={r}")))
        .collect();
    lines.sort_by_key(|l| l[2..].split(' ').next().unwrap().parse::<u32>().unwrap());
    (lines, err)
}

/// `to_hstring` of a vector of `w` elements whose leftmost element is `hi` and rightmost `lo`,
/// the rest `mid`.
fn hexv(w: u32, hi: u8, mid: u8, lo: u8) -> String {
    let bits: String = (0..w)
        .map(|i| match i {
            0 => hi,
            _ if i == w - 1 => lo,
            _ => mid,
        } as char)
        .collect();
    let bits = if w == 1 {
        (lo as char).to_string()
    } else {
        bits
    };
    let pad = "0".repeat((4 - bits.len() % 4) % 4) + &bits;
    (0..pad.len() / 4)
        .map(|i| {
            format!(
                "{:X}",
                u8::from_str_radix(&pad[4 * i..4 * i + 4], 2).unwrap()
            )
        })
        .collect()
}

/// The note of width `w` under `--two-state` with `--init-x` bits `x` (`b'0'` or `b'1'`).
fn want(w: u32, x: u8) -> String {
    // `a = 'X'` and the case choices `'X'`, `"0X"` never match a two-state value (A74); the
    // package's `fx` and `getx` give their literals' `--init-x` bits (A91).
    let flags = if x == b'0' { "00100100" } else { "10100111" };
    let cs = "100";
    format!(
        "W={w} q={} nq={} z={} lit={} flags={flags} rout=01100 cnt=0001 more=0011 cs={cs} zz={} d={}",
        hexv(w, b'1', b'0', b'1'),
        hexv(w, b'0', b'1', b'0'),
        hexv(w, b'0', b'0', b'0'),
        hexv(w, x, x, x),
        'Z',
        if w == 1 { "H" } else { "1" },
    )
}

#[test]
fn two_state_maps_what_the_design_below_the_top_reads() {
    let dir = tempdir("twostate");
    analyze(&dir, "twostate.vhd");
    const WS: [u32; 5] = [1, 63, 64, 65, 128];
    // Without the option the metavalues of the testbench reach the design.
    let (lines, _) = notes(&dir, &["--no-cache", "--tier=interp"], "twostate");
    assert_ne!(lines[2], want(64, b'0'), "{lines:?}");
    for (x, extra) in [(b'0', None), (b'1', Some("--init-x=1"))] {
        let want: Vec<String> = WS.iter().map(|&w| want(w, x)).collect();
        for t in tiers() {
            // Cold, then twice from the cache (the second run reads what the first stored),
            // and cycle mode, whose region has the same values.
            for mode in ["--no-cache", "", "", "--cycle"] {
                let mut f = vec!["--two-state"];
                if !mode.is_empty() {
                    f.push(mode);
                }
                f.extend(extra);
                f.extend(&t);
                let (lines, err) = notes(&dir, &f, "twostate");
                assert_eq!(lines, want, "{f:?}: {err}");
                // The design's clocked process and its concurrent statements join the region.
                if mode == "--cycle" {
                    assert!(err.contains("cycle mode: 15 of 30 processes"), "{err}");
                }
            }
        }
    }
}

/// A random `--init-x`: the bits come from the seed at run time, the same in every tier and in
/// cycle mode; another seed gives other bits.
#[test]
fn a_random_init_x_gives_the_same_bits_in_both_modes() {
    let dir = tempdir("twostate-random");
    analyze(&dir, "twostate.vhd");
    let mut first: Option<Vec<String>> = None;
    for t in tiers() {
        for mode in [None, Some("--cycle")] {
            let mut f = vec!["--two-state", "--init-x=random:7"];
            f.extend(mode);
            f.extend(&t);
            let (lines, err) = notes(&dir, &f, "twostate");
            match &first {
                None => first = Some(lines),
                Some(l) => assert_eq!(&lines, l, "{f:?}: {err}"),
            }
        }
    }
    let (other, _) = notes(&dir, &["--two-state", "--init-x=random:8"], "twostate");
    assert_ne!(Some(other), first);
}

/// A71: a `'Z'` driven onto a resolved signal below the top stays `'Z'`: an event net whose
/// idle value a package drives from components below the top (it used to hang), and a tri-state
/// bus two components drive in turn (it used to read `0`s and conflicts). The same output
/// without the option, on every tier, with either `--init-x` and under `--cycle --two-state`.
/// A pull-up `'H'` is a strong `'1'` there (A65): pulling the line low gives `'X'`.
#[test]
fn a_z_driven_onto_a_resolved_signal_stays_z() {
    let dir = tempdir("twostate-bus");
    analyze(&dir, "twostate_bus.vhd");
    let want = |two: bool| {
        let mut w = vec![
            "events=6 ev=ZZ",
            "turn=0 bus=ZZZZZZZZ",
            "turn=1 bus=10100101",
            "turn=2 bus=00111100",
        ];
        w.extend(if two {
            ["pull=1", "low=X"]
        } else {
            ["pull=H", "low=0"]
        });
        w
    };
    let mut runs = vec![vec!["--tier=interp"]];
    for t in tiers() {
        for mode in [None, Some("--cycle")] {
            for x in ["--init-x=0", "--init-x=1"] {
                let mut f = vec!["--two-state", x];
                f.extend(mode);
                f.extend(t.iter().copied());
                runs.push(f);
            }
        }
    }
    for f in runs {
        let mut args = vec!["run", "--work=work:lib", "--no-cache", "--stop-time=1us"];
        args.extend(&f);
        args.push("twostate_bus");
        let o = yavs(&dir, &args);
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(
            o.status.success(),
            "{f:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        let got: Vec<&str> = out
            .lines()
            .filter_map(|l| l.rsplit_once(": ").map(|x| x.1))
            .filter(|l| {
                ["events=", "turn=", "pull=", "low="]
                    .iter()
                    .any(|p| l.starts_with(p))
            })
            .collect();
        assert_eq!(got, want(f[0] == "--two-state"), "{f:?}: {out}");
    }
}

/// #1199: a `'Z'` driven onto an element of a resolved vector (a pad's element driver, in a
/// generate or not) stays `'Z'` in the scope of `--two-state=PATH`, as one onto a whole signal
/// does; it used to drive `'0'` against the testbench (`X` on the line).
#[test]
fn a_z_driven_onto_an_element_of_a_resolved_vector_stays_z() {
    let dir = tempdir("twostate-zelem");
    analyze(&dir, "twostate_zelem.vhd");
    for t in tiers() {
        for mode in [None, Some("--cycle")] {
            let mut args = vec![
                "run",
                "--work=work:lib",
                "--no-cache",
                "--two-state=zelem_tb.dut",
            ];
            args.extend(mode);
            args.extend(t.iter().copied());
            args.push("zelem_tb");
            let o = yavs(&dir, &args);
            let out = String::from_utf8_lossy(&o.stdout);
            assert!(
                o.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
            // The second line: `o(0)` = 0 driven against the testbench's 1 is a conflict.
            let got: Vec<&str> = out
                .lines()
                .filter_map(|l| l.split_once("pad=").map(|x| x.1))
                .collect();
            assert_eq!(got, ["101", "10X"], "{args:?}: {out}");
        }
    }
}

/// The bounds of a subtype or range below the top keep their metavalues under `--two-state`
/// (`X01` is `'X'` to `'1'`): with `--init-x=1` a variable of `X01` assigned `'0'` used to fail
/// its range check, and a loop over `X01` ran once. A two-state value never equals a metavalue
/// (A74): the one-shot `assert clk /= 'U'` of a component below the top holds while the
/// testbench's clock is still `'U'`, in both modes.
#[test]
fn two_state_keeps_the_bounds_of_subtypes() {
    let dir = tempdir("twostate-range");
    analyze(&dir, "twostate_range.vhd");
    for t in tiers() {
        for mode in [None, Some("--cycle")] {
            for x in ["--init-x=0", "--init-x=1", "--init-x=random:7"] {
                let mut args = vec!["run", "--work=work:lib", "--no-cache", "--two-state", x];
                args.extend(mode);
                args.extend(t.iter().copied());
                args.push("twostate_range");
                let o = yavs(&dir, &args);
                let out = String::from_utf8_lossy(&o.stdout);
                let err = String::from_utf8_lossy(&o.stderr);
                assert!(o.status.success(), "{args:?}: {out}{err}");
                assert!(out.contains("range n=3 q='1' u='0'"), "{args:?}: {out}");
                assert!(!out.contains("clock is U"), "{args:?}: {out}");
            }
        }
    }
}

/// A decoder function with `'-'` patterns, answered from the memo of pure calls under
/// `--two-state` too, and records of fields of 1, 63, 64, 65 and 128 elements read whole from a
/// signal: each element `'1'` or `'H'` becomes 1, every other value 0 (hand-checked counts), the
/// same on every tier and without the memo.
#[test]
fn a_memoised_decoder_and_whole_record_reads_map_as_the_elements_do() {
    let dir = tempdir("twostate-memo");
    analyze(&dir, "twomemo.vhd");
    let want: Vec<String> = (0..3u32)
        .map(|j| {
            let ones = |n: u32| {
                (0..n)
                    .filter(|k| matches!((k + 4 * j + 3) % 9, 3 | 7))
                    .count()
            };
            let s = if j == 0 { '1' } else { '0' };
            format!(
                "rec{j} a={} b={} c={} d={} e={} s='{s}' sum=169",
                ones(1),
                ones(63),
                ones(64),
                ones(65),
                ones(128)
            )
        })
        .collect();
    let last = |o: &Output| -> Vec<String> {
        let out = String::from_utf8_lossy(&o.stdout);
        let l: Vec<String> = out
            .lines()
            .filter_map(|l| l.split_once(": rec").map(|(_, r)| format!("rec{r}")))
            .collect();
        l[l.len() - 3..].to_vec()
    };
    for t in tiers() {
        let mut args = vec!["run", "--work=work:lib", "--two-state"];
        args.extend(&t);
        args.push("twomemo");
        let o = yavs(&dir, &args);
        assert!(
            o.status.success(),
            "{t:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(last(&o), want, "{t:?}");
        let mut c = Command::new(env!("CARGO_BIN_EXE_yavs"));
        c.current_dir(&dir)
            .env("YAVS_STD_CACHE", "off")
            .env("YAVS_NO_PMEMO", "1")
            .args(["--color", "never"])
            .args(&args);
        let plain = c.output().expect("run yavs");
        assert_eq!(plain.stdout, o.stdout, "{t:?}: the memo changed the output");
        // Plain cycle mode (nine values) prints what the normal mode prints.
        let mut normal = vec!["run", "--work=work:lib"];
        normal.extend(&t);
        normal.push("twomemo");
        let n = yavs(&dir, &normal);
        let mut cyc = normal.clone();
        cyc.insert(2, "--cycle");
        let c = yavs(&dir, &cyc);
        assert!(
            c.status.success(),
            "{t:?}: {}",
            String::from_utf8_lossy(&c.stderr)
        );
        assert_eq!(
            c.stdout,
            n.stdout,
            "{t:?}: {}",
            String::from_utf8_lossy(&c.stderr)
        );
    }
}

/// The prefix of an element, slice or field read is not mapped as a whole when the part is: a
/// constant's literal still takes `--init-x` (architecture and process constants alike), and a
/// process constant indexed in a loop still maps (the guard of `ieee/user_reduce_idiom.vhd`).
#[test]
fn parts_of_constants_and_signals_read_the_bits_their_literals_took() {
    let dir = tempdir("twostate-prefix");
    analyze(&dir, "prefixmap.vhd");
    let corpus =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/corpus/ieee/user_reduce_idiom.vhd");
    let o = yavs(
        &dir,
        &[
            "analyze",
            "--std=2008",
            "--work=work:lib",
            corpus.to_str().unwrap(),
        ],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    for t in tiers() {
        for (x, want) in [(None, "n=1002111"), (Some("--init-x=1"), "n=1102333")] {
            let mut args = vec!["run", "--work=work:lib", "--two-state"];
            args.extend(&t);
            args.extend(x);
            args.push("prefixmap");
            let o = yavs(&dir, &args);
            let out = String::from_utf8_lossy(&o.stdout);
            assert!(o.status.success() && out.contains(want), "{args:?}: {out}");
        }
        let mut args = vec!["run", "--work=work:lib", "--two-state"];
        args.extend(&t);
        args.push("user_reduce_idiom");
        let o = yavs(&dir, &args);
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(
            o.status.success() && out.contains("vectors checked 1549"),
            "{t:?}: {out}"
        );
    }
}

/// Signals that only two-state processes drive are read without a map (elaboration's proof);
/// one forced or driven from the testbench, starting with a metavalue, resolved and driven
/// `'Z'`, behind an `inout` port or a port the testbench feeds still maps: its metavalues read as
/// `0` (hand-checked counts of the elements read as 1 and as 0), every operand of two-state code
/// stays `0` or `1` (`YAVS_TWO_CHECK`).
#[test]
fn only_signals_two_state_code_drives_are_read_without_a_map() {
    let dir = tempdir("twostate-clean");
    analyze(&dir, "cleansig.vhd");
    for t in tiers() {
        for x in [None, Some("--init-x=1")] {
            for cycle in [None, Some("--cycle")] {
                let mut args = vec!["run", "--work=work:lib", "--two-state"];
                args.extend(&t);
                args.extend(x);
                args.extend(cycle);
                args.push("cleansig");
                let o = yavs(&dir, &args);
                let out = String::from_utf8_lossy(&o.stdout);
                assert!(
                    o.status.success()
                        && out.contains(
                            "ok=808 forced=808 tb=808 init=808 res=808 port=1204 pin=808"
                        ),
                    "{args:?}: {out}{}",
                    String::from_utf8_lossy(&o.stderr)
                );
            }
        }
    }
}

/// #1204: a signal four-state code drives (a package's procedure through a signal `out` or
/// `inout` parameter, from a process or a concurrent call; a record or slice variable it
/// wrote) or that may hold a driven `'Z'` (a literal, an aggregate, a constant, through an alias
/// of an unresolved signal) is read with a map, as are resolved ones with two drivers, forced,
/// behind a port whose source does not qualify, fed by an out port besides their own driver, or
/// of an inout port (hand-checked counts as above).
#[test]
fn signals_four_state_code_drives_are_read_with_a_map() {
    let dir = tempdir("twostate-cleanres");
    analyze(&dir, "cleanres.vhd");
    // The scope found leaves the processes that assign a `'Z'` out (A78), a named one does not.
    // The metavalues the package's procedures with variable formals write take the `--init-x`
    // bits for the processes of the scope that call them (A91); those with signal formals stay
    // four-state.
    let base = |rec: &str, var: &str| {
        format!(
            "ok=808 unsigned=808 two=1204 z=808 agg=412 const=1204 forced=808 pkg=808 \
             upkg=808 port=214 pin=808 io=808 cc=808 rec={rec} var={var} alias=808 \
             inout=1006 subio=709 mix=1303"
        )
    };
    for (t, scope) in tiers()
        .into_iter()
        .flat_map(|t| [(t.clone(), "--two-state"), (t, "--two-state=cleanres.dut")])
    {
        for x in [None, Some("--init-x=1")] {
            let want = match (x, scope) {
                (Some(_), "--two-state=cleanres.dut") => base("16", "1616"),
                _ => base("808", "2408"),
            };
            for cycle in [None, Some("--cycle")] {
                let mut args = vec!["run", "--work=work:lib", scope];
                args.extend(&t);
                args.extend(x);
                args.extend(cycle);
                args.push("cleanres");
                let o = yavs(&dir, &args);
                let out = String::from_utf8_lossy(&o.stdout);
                assert!(
                    o.status.success() && out.contains(&want),
                    "{args:?}: {out}{}",
                    String::from_utf8_lossy(&o.stderr)
                );
            }
        }
    }
}

/// Resolved signals whose elements several processes drive one each (a generate loop, an out
/// port), and records driven field by field from reset constants made of other constants, calls
/// and generics that hold no `'Z'`, are read without a map; an element driven twice, an out port
/// with a metavalue default, a force, a `'Z'` through an alias, a partial aggregate, an element of
/// another constant, a function's result or one instance's generic still map (hand-checked
/// counts; a map dropped for any of them changes `two`, `port`, `forced`, `alias`, `pa`, `rz`,
/// `rf` or `gz`), with every start fill, on every tier and under `--cycle`.
#[test]
fn signals_driven_in_parts_or_from_clean_constants_read_right() {
    let dir = tempdir("twostate-cleanpart");
    analyze(&dir, "cleanpart.vhd");
    let base = "ok=412 two=709 port=1303 forced=808 alias=412 rok=1109 rz=1109 rf=1109";
    for t in tiers() {
        for scope in ["--two-state", "--two-state=cleanpart.dut"] {
            for fill in [None, Some("--init-x=1"), Some("--init-unset=1")] {
                // The found scope leaves the process that assigns a `'Z'` out (A78), and with it
                // the `--init-x` bits of `K_X`.
                let want = match fill {
                    Some("--init-unset=1") => "ok=16 two=412 port=1303 forced=808 alias=412 \
                        rok=614 rz=614 rf=614 rx=1208 pa=317 g1=16 gz=313"
                        .to_string(),
                    Some(_) if scope != "--two-state" => {
                        format!("{base} rx=812 pa=812 g1=412 gz=709")
                    }
                    _ => format!("{base} rx=1703 pa=812 g1=412 gz=709"),
                };
                for cycle in [None, Some("--cycle")] {
                    let mut args = vec!["run", "--work=work:lib", scope];
                    args.extend(&t);
                    args.extend(fill);
                    args.extend(cycle);
                    args.push("cleanpart");
                    let o = yavs(&dir, &args);
                    let out = String::from_utf8_lossy(&o.stdout);
                    assert!(
                        o.status.success() && out.contains(&want),
                        "{args:?}: {out}{}",
                        String::from_utf8_lossy(&o.stderr)
                    );
                }
            }
        }
    }
}

/// A concurrent copy, gate, conditional or expression of signals that hold only `0` and `1` (a
/// register, another such copy) with literals `0` and `1` runs in the kernel; one that reads a
/// port the testbench feeds (`'X'` and `'U'` elements) or a forced signal, or has a metavalue
/// literal, keeps its lowered code and maps (hand-checked counts: an unmapped metavalue counts as
/// neither 1 nor 0), with every start fill, on every tier and under `--cycle`. Compares with
/// `'L'` and `'H'` are in `hlcmp.vhd`.
#[test]
fn copies_of_clean_signals_run_in_the_kernel_and_others_map() {
    let dir = tempdir("twostate-cleancopy");
    analyze(&dir, "cleancopy.vhd");
    for t in tiers() {
        for scope in ["--two-state", "--two-state=cleancopy.dut"] {
            for (fill, want) in [
                (
                    None,
                    [
                        "ok=1311 chain=1311 pin=1212 forced=1905 gate=1311 gpin=618 mux=1311 mlit=1410 ",
                        " prog=1212 ppin=1509",
                    ],
                ),
                (
                    Some("--init-x=1"),
                    [
                        "ok=1311 chain=1311 pin=1212 forced=1905 gate=1311 gpin=618 mux=1311 mlit=816 ",
                        " prog=1212 ppin=1509",
                    ],
                ),
                (
                    Some("--init-unset=1"),
                    [
                        "ok=1113 chain=1113 pin=1212 forced=1509 gate=1113 gpin=618 mux=1113 mlit=1311 ",
                        " prog=1212 ppin=1509",
                    ],
                ),
            ] {
                for cycle in [None, Some("--cycle")] {
                    let mut args = vec!["run", "--work=work:lib", scope];
                    args.extend(&t);
                    args.extend(fill);
                    args.extend(cycle);
                    args.push("cleancopy");
                    let o = yavs(&dir, &args);
                    let out = String::from_utf8_lossy(&o.stdout);
                    assert!(
                        o.status.success() && want.iter().all(|w| out.contains(w)),
                        "{args:?}: {out}{}",
                        String::from_utf8_lossy(&o.stderr)
                    );
                }
            }
        }
    }
}

/// #1203: the metavalues of a record constant's literal take their `--init-x` bits under
/// `--two-state`, as a vector constant's do: read whole, by field, by element in a loop, by a
/// scalar field, of a record and of an array of records, the same bits in both modes on every
/// tier (`random` from the same seed); without `--two-state` they stay what they are.
#[test]
fn record_constants_take_their_init_x_bits_in_both_modes() {
    let dir = tempdir("twostate-recx");
    analyze(&dir, "recx.vhd");
    let cases = [
        (
            "cycle_recx",
            "v=X1U0UUUXXX-1W0Z0",
            [
                "v=0100000000010000",
                "v=1110111111111010",
                "v=0110111010111010",
            ],
        ),
        (
            "cycle_recx2",
            "v=X1U0X1U0UXUX",
            ["v=010001000000", "v=111011101111", "v=110011101111"],
        ),
    ];
    for t in tiers() {
        for (top, four, two) in cases {
            for cycle in [None, Some("--cycle")] {
                let mut args = vec!["run", "--work=work:lib"];
                args.extend(&t);
                args.extend(cycle);
                args.push(top);
                let out = String::from_utf8_lossy(&yavs(&dir, &args).stdout).into_owned();
                assert!(out.contains(four), "{args:?}: {out}");
                for (x, want) in ["--init-x=0", "--init-x=1", "--init-x=random:5"]
                    .iter()
                    .zip(two)
                {
                    let mut args = vec!["run", "--work=work:lib", "--two-state", x];
                    args.extend(&t);
                    args.extend(cycle);
                    args.push(top);
                    let o = yavs(&dir, &args);
                    let out = String::from_utf8_lossy(&o.stdout);
                    assert!(o.status.success() && out.contains(want), "{args:?}: {out}");
                }
            }
        }
    }
}

/// A87: a constant read whole maps once per run and a `(others => meta)` of a run-time length maps
/// without a call per element, with the bits the read of the literal gave before (two reads of
/// one constant differ under `random`, a `'-'` kept by `std_match`, a driven `'Z'` kept), with
/// and without `--init-x`, in both modes on every tier.
#[test]
fn constants_and_splats_keep_their_bits_when_mapped_once() {
    let dir = tempdir("twostate-litfold");
    analyze(&dir, "litfold.vhd");
    let four = [
        "v=X1UWXX1UWXX1U0-ZWL0X-1HUUUU0X-11--000111111--LL0000XXX1000000000 z='Z'",
        "v=X1UWXX1UWXX1U0-ZWL0X-1HUUUU0X-11--0001111--LL0000XXXXX1000000000 z='1'",
    ];
    let zero = [
        "v=0100001000010000000001100000001100000111111000000000001000000000 z='Z'",
        "v=0100001000010000000001100000001100000111100000000000001000000000 z='1'",
    ];
    let cases: [(&[&str], [&str; 2]); 5] = [
        (&[], four),
        (&["--two-state"], zero),
        (&["--two-state", "--init-x=0"], zero),
        (
            &["--two-state", "--init-x=1"],
            [
                "v=1111111111111011100111111110111111000111111110000001111000000000 z='Z'",
                "v=1111111111111011100111111110111111000111111000000111111000000000 z='1'",
            ],
        ),
        (
            &["--two-state", "--init-x=random:5"],
            [
                "v=0111101000011000000001110000001100000111111100000000111000000000 z='Z'",
                "v=0111101000011000000001110000001100000111110000000000111000000000 z='1'",
            ],
        ),
    ];
    for t in tiers() {
        for cycle in [None, Some("--cycle")] {
            for (flags, want) in cases {
                let mut args = vec!["run", "--work=work:lib"];
                args.extend(flags);
                args.extend(&t);
                args.extend(cycle);
                args.push("cycle_litfold");
                let o = yavs(&dir, &args);
                let out = String::from_utf8_lossy(&o.stdout);
                let got: Vec<&str> = out
                    .lines()
                    .filter_map(|l| l.find("v=").map(|i| &l[i..]))
                    .collect();
                assert!(o.status.success() && got == want, "{args:?}: {out}");
            }
        }
    }
}

/// A composite constant whose value is not folded (made by a function, a deferred constant, a
/// record built from other constants or a generic), read as a whole in a process body, reads a
/// copy mapped once per process and site in its declarative part: the bits main gave by mapping
/// at every read, for every fill, tier and mode (`litobj.out`, as `litpart.out`).
#[test]
fn whole_constant_reads_keep_their_bits() {
    let dir = tempdir("twostate-litobj");
    analyze(&dir, "litobj.vhd");
    let want = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/cycle/litobj.out"),
    )
    .unwrap();
    for case in want.lines() {
        let (flags, want) = case.split_once(": ").unwrap();
        let flags = flags.trim_start_matches("four");
        let want: Vec<&str> = want.split(" | ").collect();
        for t in tiers() {
            for cycle in [None, Some("--cycle")] {
                let mut args = vec!["run", "--work=work:lib"];
                args.extend(flags.split_whitespace());
                args.extend(&t);
                args.extend(cycle);
                args.push("cycle_litobj");
                let o = yavs(&dir, &args);
                let out = String::from_utf8_lossy(&o.stdout);
                let got: Vec<&str> = out
                    .lines()
                    .filter_map(|l| l.find("v=").map(|i| &l[i..]))
                    .collect();
                assert!(o.status.success() && got == want, "{args:?}: {out}");
            }
        }
    }
}

/// A87: a part of a constant read by a run-time index (an element, a field of one, a row of a
/// logic array, a two-level chain) reads a copy of the constant mapped once per site under the
/// run's `--init-x`, each part numbered from its own first element: the bits main gave by
/// mapping at every read, for every fill, tier and mode (`litpart.out`: one line per fill, the
/// reports of a run joined by ` | `).
#[test]
fn run_time_indexed_parts_keep_their_bits() {
    let dir = tempdir("twostate-litpart");
    analyze(&dir, "litpart.vhd");
    let want = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/cycle/litpart.out"),
    )
    .unwrap();
    for case in want.lines() {
        let (flags, want) = case.split_once(": ").unwrap();
        let flags = flags.trim_start_matches("four");
        let want: Vec<&str> = want.split(" | ").collect();
        for t in tiers() {
            for cycle in [None, Some("--cycle")] {
                let mut args = vec!["run", "--work=work:lib"];
                args.extend(flags.split_whitespace());
                args.extend(&t);
                args.extend(cycle);
                args.push("cycle_litpart");
                let o = yavs(&dir, &args);
                let out = String::from_utf8_lossy(&o.stdout);
                let got: Vec<&str> = out
                    .lines()
                    .filter_map(|l| l.find("v=").map(|i| &l[i..]))
                    .collect();
                assert!(o.status.success() && got == want, "{args:?}: {out}");
            }
        }
    }
}

/// Plain `--two-state` names the undriven inputs of the design under test that start with a
/// metavalue (it reads 0 there); a driven design and a run without the option say nothing.
#[test]
fn two_state_names_inputs_nothing_drives() {
    let dir = tempdir("twonote");
    analyze(&dir, "twonote.vhd");
    let line = "two-state: 1 input driven by nothing read as 0: twonote.v";
    for drive in [false, true] {
        let g = format!("-gdrive={drive}");
        let run = |flags: &[&str]| {
            let mut args = vec!["run", "--work=work:lib", "--no-cache", "--tier=interp", &g];
            args.extend(flags);
            args.push("twonote");
            let o = yavs(&dir, &args);
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stderr).into_owned()
        };
        assert_eq!(run(&["--two-state"]).contains(line), !drive);
        assert!(!run(&[]).contains("driven by nothing"));
        // Cycle mode keeps its own summary line.
        assert!(!run(&["--cycle", "--two-state"]).contains(line));
    }
}

/// #1215: an `'L'` or `'H'` literal a two-state value is compared with is `0` or `1` (A65), in
/// `=`, `/=`, `?=`, `?/=`, `case` (a `'H'` choice before `'1'` wins, as `"HH"` before `"11"`)
/// and selected assignments, on scalars, elements and vectors of widths 1 to 128, in a function
/// of the architecture and through a named constant; metavalues keep their meaning (`"HX"`). The
/// same counts in both modes, on every tier, with every start fill, with the region holding all
/// but the testbench; without the option the literals keep their nine-valued meaning.
#[test]
fn l_and_h_literals_compare_as_0_and_1_in_both_modes() {
    let dir = tempdir("twostate-hlcmp");
    analyze(&dir, "hlcmp.vhd");
    const TWO: &str = "o=8,8,8,8,4,8,8,4,8,4,4,8,8,8,8,8,0,4,4, w=8,8,8,8,8,8,8,8,8,8, top=16";
    const UNSET1: &str = "o=8,8,8,8,4,8,8,4,8,4,4,8,8,8,8,8,16,4,4, w=8,8,8,8,8,8,8,8,8,8, top=16";
    const NINE: &str = "o=0,0,0,16,0,0,16,0,0,0,0,8,8,8,0,0,0,0,0, w=0,0,0,0,0,0,0,0,0,0, top=16";
    let run = |flags: &[&str]| {
        let mut args = vec!["run", "--work=work:lib"];
        args.extend(flags);
        args.push("hlcmp");
        let o = yavs(&dir, &args);
        let out = String::from_utf8_lossy(&o.stdout).into_owned();
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(o.status.success(), "{args:?}: {out}{err}");
        (out, err)
    };
    for t in tiers() {
        let (out, _) = run(&t);
        assert!(out.contains(NINE), "{t:?}: {out}");
        for scope in ["--two-state", "--two-state=hlcmp"] {
            for (fill, want) in [
                (None, TWO),
                (Some("--init-x=1"), TWO),
                (Some("--init-unset=1"), UNSET1),
            ] {
                for cycle in [None, Some("--cycle")] {
                    let mut flags = vec![scope];
                    flags.extend(&t);
                    flags.extend(fill);
                    flags.extend(cycle);
                    let (out, _) = run(&flags);
                    assert!(out.contains(want), "{flags:?}: {out}");
                }
            }
        }
    }
    // Every process but the testbench's is in the region: the counts above are its own.
    let (_, err) = run(&["--cycle", "--two-state", "--cycle-report"]);
    assert!(
        err.contains("cycle mode: 33 of 34 processes run cycle-based"),
        "{err}"
    );
}

/// #1215: a comparison of a constant or generic with an `'L'`, `'H'` or metavalue literal, which
/// analysis or elaboration could fold with nine values, gives what two-state code gives: a
/// constant `'1'` equals `'H'`, a vector `"10"` equals `"HL"`, a generic `'X'` read from outside
/// is `0` (a named constant `'X'` keeps its meaning), concurrent (whose kernel-native forms and
/// skipped wakes rest on such folds) and in a process, in both modes, on every tier, with every
/// `--init-x`, and with the skipped wakes checked.
#[test]
fn folded_comparisons_with_l_and_h_take_two_state_values() {
    let dir = tempdir("twostate-hlfold");
    analyze(&dir, "hlfold.vhd");
    let run = |flags: &[&str], want: &str| {
        let mut args = vec!["--color", "never", "run", "--work=work:lib"];
        args.extend(flags);
        args.push("hlfold");
        let o = Command::new(env!("CARGO_BIN_EXE_yavs"))
            .current_dir(&dir)
            .env("YAVS_STD_CACHE", "off")
            .env("YAVS_TWO_CHECK", "1")
            .env("YAVS_IDLE_SKIP", "check")
            .args(&args)
            .output()
            .expect("run yavs");
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(
            o.status.success() && out.contains(want),
            "{flags:?}: {out}{}",
            String::from_utf8_lossy(&o.stderr)
        );
    };
    for t in tiers() {
        run(&t, "o=aaaccc p=aaaccc");
        for scope in ["--two-state", "--two-state=hlfold"] {
            for fill in [None, Some("--init-x=1")] {
                for cycle in [None, Some("--cycle")] {
                    let mut flags = vec![scope];
                    flags.extend(&t);
                    flags.extend(fill);
                    flags.extend(cycle);
                    run(&flags, "o=cccaca p=cccaca");
                }
            }
        }
    }
}

/// A91: a package subprogram called below the top-level unit is two-state: its `'L'`/`'H'`
/// literals are `0`/`1` (a compare, a local variable, a `case` choice, a call on a constant), an
/// assigned `'X'` takes `--init-x` (`o(4)`), a compared one keeps its meaning (`o(3)`), and a
/// procedure's `'Z'` driven through a signal formal stays `'Z'` (`z`: a vector and a scalar
/// formal of package procedures, which work on signals and stay four-state, and one of the
/// architecture's; and an event test of a package comparing a released line with `"ZZ"`, which
/// stays four-state too and is false, as a compare of a signal formal with `'H'` is, whose process
/// stays out of the region (`n`)); a protected method runs its one body, whose `'H'` two-state
/// code reads as 1 (`m`). The testbench's own calls stay four-state (`tb`), also with the testbench in the
/// scope, and so does a function that declares a function (`n`), whose process stays out of the
/// region, and a call from logic of the top-level unit (`h`), which stays out with `--cycle=TOP`.
/// Both modes, every tier, with the region holding the rest.
#[test]
fn package_code_below_the_top_is_two_state() {
    let dir = tempdir("twostate-pkcmp");
    analyze(&dir, "pkcmp.vhd");
    let run = |flags: &[&str]| {
        let mut args = vec!["run", "--work=work:lib"];
        args.extend(flags);
        args.push("pkcmp");
        let o = yavs(&dir, &args);
        let out = String::from_utf8_lossy(&o.stdout).into_owned();
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(o.status.success(), "{args:?}: {out}{err}");
        (out, err)
    };
    for t in tiers() {
        let (out, _) = run(&t);
        let nine = "o=0,0,0,16,0,0,0 n=0 z=16 tb=0 h=0 m=0";
        assert!(out.contains(nine), "{t:?}: {out}");
        for (scope, z) in [("--two-state", 16), ("--two-state=pkcmp", 0)] {
            for (fill, x) in [(None, 0), (Some("--init-x=1"), 16)] {
                for cycle in [None, Some("--cycle"), Some("--cycle=pkcmp")] {
                    if cycle == Some("--cycle=pkcmp") && scope == "--two-state" {
                        continue;
                    }
                    let mut flags = vec![scope];
                    flags.extend(&t);
                    flags.extend(fill);
                    flags.extend(cycle);
                    let (out, _) = run(&flags);
                    let want = format!("o=8,8,8,0,{x},0,16 n=0 z={z} tb=0 h=0 m=16");
                    assert!(out.contains(&want), "{flags:?}: {out}");
                }
            }
        }
    }
    let (_, err) = run(&["--cycle", "--two-state", "--cycle-report"]);
    assert!(
        err.contains("cycle mode: 9 of 16 processes run cycle-based")
            && err.contains("E4101 a call of `pk_n`, whose package code stays four-state there"),
        "{err}"
    );
    let (_, err) = run(&["--cycle=pkcmp", "--two-state=pkcmp", "--cycle-report"]);
    assert!(
        err.contains("cycle mode: 9 of 16 processes run cycle-based")
            && err.contains("E4101 a call of `pk_h`, whose package code stays four-state there"),
        "{err}"
    );
}
