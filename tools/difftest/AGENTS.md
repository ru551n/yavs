# AGENTS.md: tools/difftest/ (differential simulation harness)

Read the root `AGENTS.md` and `tools/AGENTS.md` first. This file is for an agent about to change
the harness or run it. `tools/difftest/README.md` is the full contract (test header, canonical
form, ignore set, templates, placeholders); this file only summarises it. The test files
themselves are described in `tests/corpus/AGENTS.md`.

## 1. Purpose and boundaries

- Runs every `tests/corpus/**/*.vhd` testbench on a candidate simulator (`sim1`, `sim2`, `yavs` or
  any bash template), normalises its output to the canonical event form and compares it with the
  checked-in reference-simulator `<name>.expected`. CI needs no reference simulator. The M2 check: every group equal to
  the reference simulator at 1 thread, 4 threads and 4 threads shuffled (#65).
- With `{threads}` in the template, `--threads 4` also requires the 1- and 4-thread outputs to be
  identical (root rule 3).
- Not here: the analysis corpora (`tools/corpus`), the in-tree Rust corpus test
  (`crates/yavs-lower/tests/corpus.rs`, which runs the same files without the CLI).
- Python 3 stdlib only.

## 2. Map

| File | What |
|---|---|
| `difftest.py` | Harness: templates `sim1`, `sim2`, `YAVS`, `YAVS_AUTO` (`--tier=auto`, compared with the same `.expected`: rule 5), `YAVS_CLIFT`, `YAVS_CLIFT_AUTO` (`--tier=clift`, `clift-auto`, likewise; the LLVM templates `yavs-llvm`, `yavs-auto3`, `yavs-auto3-eager`, `yavs-mixed` went with the LLVM tier, 2026-11-08), `YAVS_CLIFT_CHECK` (`yavs-clift-check`: every process with one suspension point gets a copy from its third activation, every skip of a drive in generated code, and of a record drive against its image from the first scatter on, is held against the kernel's full test, and every table lookup of a kernel program against its operators, `YAVS_PROG_TABLE=check`), `YAVS_CLIFT_COUNT1` (`yavs-clift-count1`: the count rule of `--tier=auto` at a count of 1 with the run waiting for what it asks, so hold, gate, copies and native-frame code run on every test), `YAVS_CLIFT_CHEAP`, `YAVS_CLIFT_CHEAPALT` (`yavs-clift-cheap`, `yavs-clift-cheapalt`: `--tier=clift` with every block, or every second block, lowered as code that never ran, `YAVS_CLIFT_CHEAP=all|alt`), `YAVS_INTERP` (`--tier=interp`; plain `yavs` uses the default tier of the build), `normalise()`, `yavs_fatal()` (yavs runtime diagnostics to `fatal` events), ignore masks, `--bless`, `--json`, `--threads`, `--shuffle`, `--filter`, `--exclude` (the complement; gc-stress builds skip `composite/aggregate_fill`, #852), `--jobs` (max 8), `--list`, `--no-sandbox` |
| `cyclegate.py` | The cycle mode gate (README "Cycle mode gate"; like every cycle tool here exact by default, `--contract exact`: `--cycle` without `--two-state` and `YAVS_CYCLE_EXACT_CLOCKS=1`; `--contract two-state` runs `--cycle --two-state`; a difference the contract classes explain completely is `contract`, any other fails (README "Contract classes"; the classes live here, shared by the other cycle tools): the corpus, `crates/yavs/tests/cycle` and the bench designs, normal against `--cycle` with one binary, in buckets, with the members per test; `cyclegate.expected` lists the reviewed differences with the checksum of each diff; exit 1 when one differs otherwise. Run before every push of cycle code |
| `cyclebig.py` | The cycle gate for big designs, required before every push that changes membership (README "Cycle mode gate"): realbench worlds (NEORV32 dual_full and Microwatt CoreMark short, about a minute) normal against `--cycle` to one stop time each (`GATE`), exit status (Microwatt: 1 normal, 0 cycle by decision), console, the files the run writes (instruction traces, UART logs) and the member count (`GATE`) compared; a missing world fails |
| `cyclereplay.py` | The replay gate of cycle mode (README "Cycle mode gate"): recorded `yavs run` command lines of a test runner (JSON lines, `--record` makes the file from a VUnit output directory), each run normal and `--cycle` in its own copy of the run's directory, on private copies of its libraries (never written; `--libs DIR` keeps them for a warm replay, `--warm` fails one that compiles; the summary counts the cache hits); exit status, end time (stop and finish events), canonical console without the delta of stamps, the summary line and the reports of cycle-based processes, and the files the run wrote; exit 1 on a difference; `--selftest`. Run before every push of cycle code when a command file exists |
| `scopecheck.py BIN CMDS... --std DIR --out OUT [--modes]` | The check of the design under test that `--two-state` (and `--cycle` next to it) find without PATH (A64, A76): recorded command lines (as `cyclereplay.py` takes them), one run per testbench with `--cycle --two-state --cycle-report --print-hierarchy`, the `design under test:` line against an oracle of labels and entity names (the check's only, the rule reads no names); `--modes` also requires the same scope under `--cycle-strict`, `--no-asserts` and normal `--two-state`; exit 1 when a run fails or a mode finds another scope |
| `cyclefuzz.py` (`gen`, `run`, `shrink`, `check`) | The differential fuzzer of cycle mode (README "Cycle mode fuzzer"): random designs in the region's subset with a seeded testbench printing every output twice a clock, normal against `--cycle` (cold and from the cache, both tiers, every Nth seed with the region's own checks), the members per design; `shrink` reduces a failing seed (processes, statements, signals, constants, expressions, widths); a fixed-seed run is a gate of cycle code (`crates/yavs-cycle/AGENTS.md` section 5) |
| `cyclewave.py --comparer WAVEQ` | Waves of cycle mode (A52): the `cycle` and `bench` designs of `cyclegate.py` normal and `--cycle` (`--contract`) with `--wave`, compared per signal and time step by `crates/yavs-wave/examples/waveq.rs`; a value or a name on one side only differs (a memory W0802 names excepted); under `--contract two-state` value differences are `contract` (two-state by design) |
| `seedgate.py [--seed N] [--tiers auto,clift] [--two-state]` | The determinism gate of `--init-unset` and `--init-x` (A68): the designs of `cyclegate.py` with one `random` seed in every tier, at 1 and 4 threads, with `--shuffle`, normal and `--cycle` (with `--two-state`: every run two-state), compared within each mode; the warm cycle run after another seed must take the analysis from the cache (no other one stored) and give the cold output; exit 1 on a difference. Run before every push that touches start values or seeds |
| `seeddiff.py --bin Y --cwd D -- run ...` | The run-count safety net of cycle mode: the signals driven by the processes outside the region whose result may depend on the deltas their inputs change in (`YAVS_CYCLE_SEEDS`), traced at the end of every time step in both modes (`YAVS_TRACE`) and compared; a metavalue read two-state is counted apart; exit 1 on any other difference. Run it on a big design before a change that lets logic feeding such a process join |
| `external.py` | The reference simulators' own self-checking regression tests, run in place from the corpus cache on yavs and the reference simulator, each mismatch classified (README "External regression tests"); `--oracle --check` against `external-*.pass` without a reference simulator (CI) |
| `external-sim1.pass`, `external-sim2.pass` | Tests that pass both ways; CI gates them |
| `reach.py --counters A,B [--candidate T ...] [--filter RE]` | The reach check of a perf or optimiser change: the corpus on the given templates with `YAVS_COUNTERS=1`, the named counters summed; exit 1 when one is zero over the whole set, so a new path that no test runs is seen before it lands. Output is compared by `difftest.py`, not here |
| `report.sh` | Build `yavs`, run at 1, 4 and 4 shuffled threads, write `tests/corpus/RESULTS.md` (scratch `~/.cache/rsim-difftest2.<pid>`, removed afterwards) |
| `report.py` | `--json` results to `RESULTS.md`, failures grouped with an owner guess per code/message |
| `README.md` | The contract |

## 3. Design decisions that bind this module

| Decision | Why | Source |
|---|---|---|
| The reference simulator is the reference; `ref=hand` marks tests where the reference simulator is wrong (hand-edited `.expected` to the LRM result) | LRM policy: the LRM wins where clear | README "Test header", `docs/plan.md` "Verification" |
| yavs is compared strictly (no ignored fields by default); a test may opt into `ignore=order` with a comment | Same-cycle report order is unspecified by the LRM | README "Ignore set", `docs/decisions.md` |
| Header `relaxed`: each candidate's relaxing switch (`{relaxed}`), yavs also `-Wno-W1904` (and `-Wno-W1302` for 1993 homograph pairs); analysis output only when analysis fails | Tests of constructs only `--relaxed` accepts, compared without analysis warnings | README "Test header", #285 |
| Exit codes 97 (analysis) and 98 (elaboration) are reserved for the harness | Compile failures reported as such | README "Plugging yavs in" |
| yavs reports in the reference simulator's format on stdout; runtime errors are diagnostics on stderr (`error[E3xxx]`, `= note: at T, delta D`) | One canonical form | README; `docs/cli-contract.md` 5 |
| yavs writes a process path dotted, the reference simulators with colons: `normalise()` turns a yavs path into the reference form (`lrm_path`), on the path field only, so everything else compares as printed | Dotted output is the maintainer's choice; no comparison is weakened | #975, `docs/decisions.md` "Dotted paths" |
| Every run `timeout 300 systemd-run --user --scope -p MemoryMax=2G`, at most 8 at once; work dirs under `~/.cache/yavs-difftest/run-<pid>` (unique per process; `DIFFTEST_CACHE` overrides); a run removes its passing cases and itself on exit, keeps failing cases and prints the path | Root rule 15; the shared directory grew to 47 GB | README, `test_cleanup.py` |
| `cyclereplay.py` takes out of the console only what cycle mode drops by design: the delta of stamps, the summary line, notes and warnings of processes holding dropped asserts and reports, library warnings of any cycle-based process, each found by the `Process NAME (file:line)` line of the record, never by the `-` path of the canonical form; a stop or finish event is never taken out, and the end time is compared on its own | A first version of the gate's rule (a `-` path forgiven while any unlabelled member holds dropped asserts) can hide the lost report of an unlabelled outside process; a STOP one clock early passed every earlier gate | `cyclereplay.py`; `crates/yavs-cycle/AGENTS.md` section 5 |
| Under `--contract two-state` a difference is `contract` only when the contract classes (README "Contract classes": a metavalue read as a digit, library metavalue warnings of processes downstream of the region, members' library warnings, a failed check's code and place) explain all of it, each one way and on its own evidence; what is left fails. A copied clock's delta order and a testbench deciding on a metavalue are reviewed by hand (`cyclegate.expected` per contract) | The rule before (a difference passed whenever the exact rules gave another region) passed 97 replayed tests on their first differing line alone. Checked 2026-11-18: fuzz 0:300 under the two-state contract gives 81 `contract`, 219 same, 0 differs, and with the copied-clock fix 15ea0fe75 switched off seed 134 is the one that differs | `cyclegate.py` `contract_lines` |
| `--bless` refuses an `.expected` whose exit status differs from the header's `exit=` | A broken test cannot be blessed by accident | README "Test header" |
| `external.py` compares per run with the classes `pass` < `order` < `fatalmsg` < `delta-path` < `output`, `outcome` when the pass/fail verdict differs; the pass lists hold the tests that pass the suite's own verdict (`--oracle --write-pass`; some differ from the reference output in the comparison), and CI checks only that | CI has no reference simulator; the classes rank causes | #354 |

Decisions about the harness go in this section and README in the same commit (root `AGENTS.md`
rule 24).

## 4. Invariants and pitfalls

- `report.sh` uses `|| true` on the runs on purpose (failures become the report); a check of yours
  must never do that (root rule 13).
- `YAVS_BIN` defaults to `yavs` on `PATH`; `report.sh` uses `${CARGO_TARGET_DIR:-target}/debug/yavs`.
  With a shared `CARGO_TARGET_DIR` that can be another worktree's binary (#7).
- Changing `normalise()` changes every comparison: run the reference simulator candidate against its own
  `.expected` (must stay green) and the yavs candidate before and after.
- `external.py` reads the reference suites in place: never copy their files into the repository
  (root rule 7); its pass lists hold test names only.
- Process order inside one cycle differs from the reference simulator in places (#11); default assert message path
  (#12).

## 5. How to work here

```sh
python3 tools/difftest/difftest.py                          # reference simulator against its own .expected (needs it)
python3 tools/difftest/difftest.py --candidate yavs --threads 4 --filter 'report/|env/' -v
YAVS_BIN=$PWD/target/debug/yavs python3 tools/difftest/difftest.py --candidate yavs
YAVS_BIN=<yavs built with --features clift> python3 tools/difftest/difftest.py --candidate yavs-clift
python3 tools/difftest/difftest.py --bless --filter 'mygroup/'   # new references from the reference simulator
tools/difftest/report.sh                                    # tests/corpus/RESULTS.md
```

## 6. Coordination

- Open issues: none tracked here on 2026-11-14. The snapshot of 2026-10-18 (#65 reach the M2 check, #107 `--threads N` determinism across
  the difftest, #11 report order within a cycle, #12 default assert message path) is closed; the two differences named in section 4 were not re-checked.
