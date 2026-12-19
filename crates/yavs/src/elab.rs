//! `yavs elab` and `yavs run` (docs/cli-contract.md section 5).
//!
//! The design is re-analyzed from source: the closure of TOP is read from the library
//! manifests (each under a shared lock held only for the read, rule 14), every file is
//! analyzed with its recorded standard against one `std`/`ieee` revision (the newest in the
//! closure, or `--std`), then elaborated.

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::Args as ClapArgs;
use yavs_diag::{Diagnostic, MessageFormat, SourceMap};
use yavs_lib::{Libraries, UnitKind, UnitRef};
use yavs_sem::{Db, LangRev, Options};

use std::io::{Read, Write};

use yavs_kernel::{EndReason, RunStatus};

use crate::StdArg;
use crate::analyze::Out;

#[cfg_attr(test, derive(Debug))]
#[derive(ClapArgs)]
pub struct Common {
    /// Design revision of std/ieee; default: the newest standard in the design's closure.
    #[arg(long, value_enum)]
    std: Option<StdArg>,
    /// The library holding the top level, `NAME:PATH`.
    #[arg(long, value_name = "NAME:PATH", required = true)]
    work: String,
    /// Another library, `NAME:PATH` (repeatable).
    #[arg(long = "map", value_name = "NAME:PATH")]
    maps: Vec<String>,
    /// Turn some errors into warnings: a shared variable of a non-protected type, a pure function
    /// that calls an impure one, an `others` aggregate for an unconstrained target, a non-static
    /// actual of a signal parameter, an operation a VHDL-1993 file sees declared both implicitly
    /// and explicitly, a PSL declaration after `begin`.
    #[arg(long)]
    relaxed: bool,
    /// Read `-- psl` comments as PSL pragmas (native PSL statements are always read).
    #[arg(long)]
    psl: bool,
    /// Define a conditional analysis identifier, `NAME=VALUE`: the same definitions as when the
    /// files were analyzed, because the sources are read again.
    #[arg(long = "define", short = 'D', value_name = "NAME=VALUE", value_parser = crate::parse_define)]
    defines: Vec<(String, String)>,
    /// Warning control: `-Werror` (every warning is an error), `-Werror=CODE`, `-Wno-CODE` (do not
    /// print it), `-WCODE` (stays a warning under `-Werror`).
    #[arg(short = 'W', value_name = "FLAG")]
    warn: Vec<String>,
    /// Load a shared library for foreign subprograms (E0106 when it cannot be loaded, E0107 when a
    /// subprogram cannot be bound). Also loaded for `elab`, because a signal's initial value may call it. `:args=LAYOUT` says how its functions take their arguments:
    /// `length` (default) or `fat-pointer` (E0136 for any other).
    #[arg(long, value_name = "LIB[:args=LAYOUT]")]
    load: Vec<String>,
    /// Neither read nor write the compilation cache of the work library nor the analysed units of
    /// the libraries.
    #[arg(long)]
    no_cache: bool,
    /// Directory of the std/ieee units shared by all libraries, or `off` (default: `$YAVS_STD_CACHE`,
    /// else `yavs/std` in the user's cache directory).
    #[arg(long, value_name = "DIR|off")]
    std_cache: Option<std::ffi::OsString>,
    /// What to do with the `-- yavs coverage exclude` directives in the sources: `apply` (check
    /// them and waive the combinations they name) or `ignore` (read none of them; a note says how
    /// many were left out).
    #[arg(long, value_enum, value_name = "MODE", default_value = "apply")]
    coverage_directives: DirectivesArg,
    /// Keep every port its own signal instead of an alias of its actual (to compare against the
    /// default).
    #[arg(long)]
    no_collapse_ports: bool,
    /// Print the elaborated hierarchy (for debugging yavs).
    #[arg(long, hide = true)]
    print_hierarchy: bool,
    /// `ENTITY`, `ENTITY.ARCH` or `CONFIGURATION` in the work library.
    #[arg(value_name = "TOP")]
    top: String,
    /// A generic of the top level, `-gNAME=VALUE` (the value is taken verbatim).
    #[arg(short = 'g', value_name = "NAME=VALUE", value_parser = crate::parse_define)]
    generics: Vec<(String, String)>,
}

/// What `--coverage-directives` takes.
#[cfg_attr(test, derive(Debug))]
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DirectivesArg {
    /// Check the directives and waive what they name.
    Apply,
    /// Read none of them.
    Ignore,
}

#[cfg_attr(test, derive(Debug))]
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum OnOffArg {
    On,
    Off,
}

#[cfg_attr(test, derive(Debug))]
#[derive(Clone, Copy, clap::ValueEnum)]
enum ResolutionArg {
    Fs,
    Ps,
    Ns,
    Us,
    Ms,
    Sec,
}

/// The line naming the design under test yavs found for the options without PATH (A64).
fn dut_line(e: &yavs_elab::Elaborated, roots: &[yavs_elab::ScopeId]) -> String {
    let sc = &e.scopes;
    let flags: Vec<&str> = [("--cycle", sc.cycle_auto), ("--two-state", sc.two_auto)]
        .into_iter()
        .filter_map(|(f, on)| on.then_some(f))
        .collect();
    let flags = flags.join(" and ");
    match roots {
        [] => format!(
            "design under test: none found, no instance holds RTL (the scope of {flags} is empty)"
        ),
        _ => format!(
            "design under test: {} (the scope of {flags}; an option's PATH chooses another)",
            e.scope_paths(roots).join(", ")
        ),
    }
}

/// A scope option's paths: none given is the design under test.
fn scope_req(paths: Option<&Vec<String>>) -> Option<yavs_elab::ScopeReq> {
    paths.map(|p| match p.is_empty() {
        true => yavs_elab::ScopeReq::Auto,
        false => yavs_elab::ScopeReq::Paths(p.clone()),
    })
}

#[cfg_attr(test, derive(Debug))]
#[derive(ClapArgs)]
#[command(group(clap::ArgGroup::new("cycle_mode").multiple(true)
    .args(["cycle", "cycle_strict", "cycle_report"])))]
pub struct RunArgs {
    #[command(flatten)]
    common: Common,
    /// A report at or above this severity stops the simulation with exit 1. Without the
    /// option the default is `failure`, and an `error` report is printed, the run continues
    /// and exits 1 at the end; given explicitly, a report below the level never fails the run.
    #[arg(long, value_enum)]
    exit_severity: Option<SeverityArg>,
    /// `off` suppresses the warnings raised inside `ieee` packages, such as `NUMERIC_STD.TO_INTEGER:
    /// metavalue detected` (default `on`).
    #[arg(long, value_name = "on|off", value_enum)]
    ieee_warnings: Option<OnOffArg>,
    /// Write an FST waveform file of the whole design (an unwritable path is E0801).
    #[arg(long, value_name = "FILE.fst")]
    wave: Option<String>,
    /// Record only signals whose path (`top.u1.sig`) matches this glob (repeatable).
    #[arg(long, value_name = "GLOB")]
    wave_include: Vec<String>,
    /// Do not record signals or scopes whose path matches this glob (repeatable).
    #[arg(long, value_name = "GLOB")]
    wave_exclude: Vec<String>,
    /// Leave out arrays and vectors with more elements than this.
    #[arg(long, value_name = "N", default_value = "65536")]
    wave_max_array: usize,
    /// With `--wave`: also record the variables of processes and shared variables (sampled at the
    /// end of each time step); the include and exclude globs apply to `top.proc.var`. A debug
    /// session (`--dap`, `--interactive`, `--do`) that records a wave does this on its own.
    #[arg(long, requires = "wave")]
    wave_variables: bool,
    /// Print the wall and CPU time of each phase (analyze, elaborate, init, simulate) to
    /// standard error when the simulation ends.
    #[arg(long)]
    time_report: bool,
    /// Sample where the simulation spends its time and print the busiest processes, instances
    /// and subprograms to standard error when the run ends; with FILE also write them as
    /// JSON.
    #[arg(long, value_name = "FILE", num_args = 0..=1, require_equals = true)]
    profile: Option<Option<String>>,
    /// Count process activations and signal events and print the busiest to standard error
    /// when the run ends; with FILE also write them as JSON. Costs run time only when given.
    #[arg(long, value_name = "FILE", num_args = 0..=1, require_equals = true)]
    activity: Option<Option<String>>,
    /// Print the counts of assertion failures and reports by severity and source place to
    /// standard error when the run ends; with `--message-format=json`, one JSON object.
    #[arg(long)]
    assert_summary: bool,
    /// Stop the simulation at this time and exit 0: a number and a unit, `10ms` or `10 ns`
    /// (a bare number is E0105).
    #[arg(long, value_name = "TIME")]
    stop_time: Option<String>,
    /// Print what every waiting process waits for when the run ends at `--stop-time` without
    /// `stop` or `finish`, or runs out of events with a process still waiting for a signal; at
    /// most MAX processes are listed per part (default 30). `kill -USR1 PID` prints the same
    /// report of a running simulation (Unix, always available).
    #[arg(long, value_name = "MAX", num_args = 0..=1, require_equals = true, default_missing_value = "30")]
    hang_report: Option<usize>,
    /// Most delta cycles at one simulated time before the run fails with E3002.
    #[arg(long, value_name = "N", default_value = "10000", value_parser = parse_max_deltas)]
    max_deltas: u32,
    /// Time resolution limit (`std.env.resolution_limit`, TIME values in reflection).
    #[arg(long, value_enum, default_value = "fs")]
    resolution: ResolutionArg,
    /// Threads for process evaluation: a number of at least 1, or `auto`, which decides while the
    /// run goes whether more threads make it faster and uses them only then (up to the CPUs the
    /// run may use, at most 8). The output does not depend on it.
    #[arg(long, value_name = "N|auto", default_value = "1", value_parser = parse_threads)]
    threads: Threads,
    /// Collect the heap of access values once this much was allocated since the last
    /// collection (and as much as that collection kept): plain bytes or a `k`, `m` or `g`
    /// suffix (powers of 1024), at least 1. Default 1m.
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    gc_threshold: Option<u64>,
    /// Run the processes of a delta cycle in a random order, to find testbenches that depend on
    /// the order. SEED defaults to 1; the seed is printed at the start so that a failing run can
    /// be replayed with `--shuffle=SEED`.
    #[arg(long, value_name = "SEED", num_args = 0..=1, require_equals = true, default_missing_value = "1")]
    shuffle: Option<u64>,
    /// The start value of what VHDL leaves at `'U'` because no initial value is given: the
    /// `std_ulogic` elements (vectors, records and arrays of them too) of signals, ports and
    /// process variables without an initial value. `0`, `1`, or `random[:SEED]`: a bit per element
    /// drawn from SEED (a new one each run when none is given; the seed is printed so that a run can
    /// be repeated). Integers and enumerations keep `'left`. Default: `'U'`.
    #[arg(long, value_name = "0|1|random[:SEED]", value_parser = parse_fill)]
    init_unset: Option<yavs_logic::start::Fill>,
    /// The value of the metavalue literals the design assigns (`'U'`, `'X'`, `'W'` anywhere,
    /// `'-'` in a default branch, alone or as `(others => ...)`), in the processes below the
    /// top-level unit: `0`, `1`, or `random[:SEED]` as for `--init-unset`. Literals in conditions,
    /// comparisons, calls, subprograms and the top-level unit stay as written; with `--two-state`
    /// every metavalue literal of a cycle-based process below the top-level unit, compared ones
    /// too, takes this value (`0` without the option).
    #[arg(long, value_name = "0|1|random[:SEED]", value_parser = parse_fill)]
    init_x: Option<yavs_logic::start::Fill>,
    /// Count coverage and write the run's coverage database (`--cov-file`). LETTERS selects the
    /// kinds, in any order: `s` statement, `b` branch, `c` condition, `e` expression, `t` toggle,
    /// `f` fsm, `a` assert, `m` combination; for example `--cov=sbt`. No kind is on by default.
    #[arg(long, value_name = "LETTERS", num_args = 0..=1, require_equals = true, default_missing_value = "")]
    cov: Option<String>,
    /// Count coverage of these kinds, comma separated (`statement`, `branch`, `toggle`, ...): the
    /// long form of `--cov=LETTERS`, not with it.
    #[arg(long, value_enum, value_delimiter = ',', value_name = "KIND,...")]
    cov_kind: Vec<CovKindArg>,
    /// With coverage on (`--cov` or `--cov-kind`): the coverage database to write (default
    /// `yavs.ycov`).
    #[arg(long, value_name = "FILE")]
    cov_file: Option<String>,
    /// With coverage on: the name of this run's test in the database (default: the enabled test
    /// case of a `runner_cfg` generic, else the top level with its `-g` generics).
    #[arg(long, value_name = "NAME")]
    cov_test: Option<String>,
    /// With coverage on: leave signals with more `bit`/`std_ulogic` scalars than this out of
    /// toggle coverage.
    #[arg(long, value_name = "N", default_value = "65536")]
    cov_toggle_max: u64,
    /// With coverage on: also leave `translate_off` ... `translate_on` regions out of the coverage.
    #[arg(long)]
    cov_exclude_translate_off: bool,
    /// With coverage on: store the text of the source files in the database, so `yavs cov report
    /// --html` needs no checkout. The source text then travels with the database.
    #[arg(long)]
    cov_embed_sources: bool,
    /// Load a VHPI plugin, `LIB[:ENTRY]` (E0901 when it cannot be loaded, E0902 when the entry
    /// point is missing).
    #[arg(long, value_name = "LIB[:ENTRY]")]
    vhpi: Vec<String>,
    /// Drop the `assert` and `report` statements of the processes below the top-level design unit
    /// (the design, and the verification components and checkers the testbench instantiates), for
    /// speed, in the normal mode and in cycle mode alike. The processes of the top-level unit keep
    /// theirs, and the statements inside subprograms run wherever they are called from (the check
    /// and logging calls of a test library among them). The start of the run says how many
    /// statements are dropped.
    #[arg(long)]
    no_asserts: bool,
    /// Cycle mode, experimental (its options and results may change in a later release): the
    /// processes of the cycle scope that can run cycle-based (clocked and combinational ones in
    /// what it supports) run as one region on a static schedule with compiled code; the rest stays
    /// in the event kernel. The scope is PATH (an instance, block, generate or process path from the
    /// top-level unit, such as `tb.dut`; `tb.g` is every iteration of generate `g`; repeat the
    /// option for more). Without PATH it is the whole design, the processes of the top-level unit
    /// under their own rules, and with `--two-state` the design under test that yavs finds (one
    /// line on standard error names it). One line on standard error says how many processes joined;
    /// `--cycle-report` lists them all, with reasons. Cycle-based processes evaluate their asserts
    /// and reports, a clocked one at its clock edge, a combinational one once its inputs are
    /// settled, with the normal mode's text, severity, time and process; one cycle mode cannot
    /// evaluate keeps its process in the event kernel (`--no-asserts` drops those below the
    /// top-level unit). `--wave` (and `--surfer`) records the signals inside the region per time
    /// step, without delta cycles. Values keep the metavalues unless the cycle scope is inside the
    /// `--two-state` scope. Not with a debug session, `--wave-variables`, `--cov`, `--vhpi` or
    /// `--activity` (E4102). The strict form is `--cycle-strict`, given instead of this option.
    #[arg(long, value_name = "PATH", num_args = 0..=1, require_equals = true,
          conflicts_with = "cycle_strict")]
    cycle: Option<Vec<String>>,
    /// Cycle mode in its strict form, experimental, instead of `--cycle` (PATH as there): the same
    /// selection, but a process of the cycle scope that is not behavioural and cannot run
    /// cycle-based is an error, and the run stops before simulation. Each error names the
    /// construct that is not supported, points at its statement, and says why and how to fix it,
    /// with the code of the reason (E4110 to E4140; E4101 for what yavs does not implement yet);
    /// one error per statement lists the processes it keeps out, sorted by file and line, at most
    /// 40.
    #[arg(long, value_name = "PATH", num_args = 0..=1, require_equals = true)]
    cycle_strict: Option<Vec<String>>,
    /// With `--cycle` or `--cycle-strict`: analyse the design for cycle mode and print the region
    /// report to standard error, or with FILE write it there: the scopes, the summary, the
    /// processes that stay in the event kernel grouped by reason (most common first), the asserts
    /// and reports `--no-asserts` drops, the clocks, the loop groups, the boundary and the
    /// cycle-based processes. Nothing is compiled or simulated; the exit status is 0 (with
    /// `--cycle-strict`, its errors come first). Without a cycle option it is E4105. An unwritable
    /// FILE is E4103, before any work.
    #[arg(long, value_name = "FILE", num_args = 0..=1, require_equals = true)]
    cycle_report: Option<Option<String>>,
    /// Two-state values (experimental): the two-state scope holds only `0` and `1`. The scope is
    /// PATH, as for `--cycle` (repeatable; the top-level unit's name puts the whole design in),
    /// or without PATH the design under test that yavs finds (with `--cycle` without PATH, its
    /// cycle scope too). A
    /// metavalue the scope reads from outside it or from a resolved signal counts as `0` (`'H'` as
    /// `1`), its literals `'U'`, `'X'`, `'Z'`, `'W'` and `'-'` take the `--init-x` value (`0`
    /// without it; `'L'` is `0`, `'H'` is `1`), and what it declares without an initial value
    /// starts at `--init-unset` (`0` without it). The rest keeps the nine values. A cycle region
    /// inside the scope is two-state too; the cycle scope must lie inside this scope or outside it
    /// (E2123). Without this option cycle mode computes with the nine values, as the normal mode
    /// does.
    #[arg(long, value_name = "PATH", num_args = 0..=1, require_equals = true)]
    two_state: Option<Vec<String>>,
    // The text names the tiers this build has, so it is built by `tier_help`.
    #[arg(long, value_enum, help = tier_help())]
    tier: Option<TierArg>,
    /// With a compiled tier: functions of more than N IR instructions stay
    /// interpreted (compile time grows faster than their size).
    #[arg(long, value_name = "N", default_value = "50000")]
    tier_max_size: usize,
    /// With `--tier=auto`: where the functions that become hot are compiled. `wait`: the run
    /// waits while one compiles instead of running it interpreted meanwhile; a tier-up thread still
    /// prepares functions alongside the run, so a run can use somewhat more than `--threads` cores
    /// for short periods; `background`: on a thread of its own, at the lowest priority of the
    /// system, alongside the run. `--tier=interp` starts no tier-up thread.
    #[arg(long, value_enum, default_value = "wait")]
    tier_compile: TierCompileArg,
    /// With `--tier=auto`: compile a function once the sampler (one sample every PERIOD
    /// microseconds) has seen the interpreter in it for BASE microseconds plus PER_INSTR
    /// nanoseconds per IR instruction it has; PERIOD 0: compile every function the interpreter
    /// enters (for tests and tuning).
    #[arg(long, value_name = "BASE,PER_INSTR,PERIOD", value_parser = heat, hide = true)]
    tier_heat: Option<[u32; 3]>,
    /// Print notes on how the run is set up (functions a compiled tier leaves interpreted or
    /// compiles).
    #[arg(long)]
    verbose: bool,
    /// Run under a Debug Adapter Protocol client: on 127.0.0.1:PORT (0 picks a free port) or
    /// on standard input and output (`stdio`). A port that cannot be opened is E0701.
    #[arg(long, value_name = "PORT|stdio", value_parser = yavs_dap::parse_transport)]
    dap: Option<yavs_dap::Transport>,
    /// End the run (exit status 130) when standard input is closed or ends, for a parent that
    /// holds a pipe to it and may die without a word (SIGKILL, a crash): the run does not outlive
    /// it, even while it waits for a debugger. Takes standard input for itself (the design and
    /// every library see the null device), so not with `--interactive`; with `--dap=stdio` the
    /// protocol stream plays this part. Waveform and coverage files are not finished.
    #[arg(long, conflicts_with = "interactive")]
    exit_on_stdin_close: bool,
    /// Run from a `yavs>` prompt: stops at time 0, then takes console commands (`help` lists
    /// them; run, step, examine, force, breakpoints, restart, source, quit).
    #[arg(long, conflicts_with = "dap")]
    interactive: bool,
    /// Run these console commands, separated by `;`. Repeatable, in order. Without
    /// `--interactive` the run then exits with its status (1 at a command that fails).
    #[arg(long = "do", value_name = "COMMANDS", conflicts_with = "dap")]
    do_commands: Vec<String>,
    /// Show the waveform in Surfer (0.6.0 or later) while the run writes it: start `surfer` from
    /// PATH, or with `=HOST:PORT` connect to a running one whose WCP server listens there.
    /// Without `--wave`, records `<top>.fst` in the directory that holds the work library.
    #[arg(long, value_name = "HOST:PORT", num_args = 0..=1, require_equals = true)]
    surfer: Option<Option<String>>,
    /// How often the waveform is written out and Surfer reloads it (default `1s`; `500ms`,
    /// `10s`); wins over `YAVS_WAVE_FLUSH`.
    #[arg(long, value_name = "DURATION", requires = "surfer", value_parser = parse_refresh)]
    surfer_refresh: Option<std::time::Duration>,
    /// `--wave` was not given and `--surfer` chose the file.
    #[arg(skip)]
    wave_default: bool,
    /// Under `--cycle`: the kernel signals the region holds and cannot export to the wave.
    #[arg(skip)]
    wave_held: Vec<u32>,
    /// In a debug session (`--dap`, `--interactive`, `--do`), show the source file COMPILED as
    /// ORIGINAL and take breakpoints in ORIGINAL: for files compiled from a rewritten copy with
    /// the same lines. Repeatable.
    #[arg(long, value_name = "COMPILED=ORIGINAL", value_parser = crate::parse_define)]
    source_map: Vec<(String, String)>,
    /// Plusargs `+NAME[=VALUE]` after the top level, seen by VHPI plugins as tool arguments.
    #[arg(value_name = "+NAME[=VALUE]", value_parser = plusarg)]
    plusargs: Vec<String>,
}

/// The compiled tiers of this build, for sentences like "this yavs has ...".
pub(crate) fn tiers_built() -> &'static str {
    #[cfg(test)]
    if crate::reference::GENERIC_TIERS.get() {
        return "the tiers `yavs --version` names";
    }
    if cfg!(feature = "clift") {
        "the Cranelift tier"
    } else {
        "no compiled tier, only `interp`"
    }
}

/// The help of `--tier`: what the tiers are and which of them this build has.
fn tier_help() -> String {
    let built = tiers_built();
    format!(
        "Execution tier: `interp` runs the interpreter alone; `auto` runs it and compiles the \
         functions that become hot (see `--tier-compile`); `clift` compiles every function \
         before time 0; `clift-auto` is another name for `auto`. A tier needs its code generator \
         in the build (error E0120 otherwise): this yavs has {built}. Default: `auto` with a compiled tier, `interp` with \
         `--dap`, `--interactive` or `--do`, and without one."
    )
}

/// `--surfer-refresh`: a duration above zero.
fn parse_refresh(s: &str) -> Result<std::time::Duration, String> {
    parse_flush_interval(s)
        .filter(|d| !d.is_zero())
        .ok_or_else(|| format!("`{s}`: use a duration above zero such as `1s` or `500ms`"))
}

/// `YAVS_WAVE_FLUSH` duration: whole `s` or `ms` (`5s`, `500ms`).
fn parse_flush_interval(s: &str) -> Option<std::time::Duration> {
    let (n, unit): (&str, fn(u64) -> std::time::Duration) = match s.strip_suffix("ms") {
        Some(n) => (n, std::time::Duration::from_millis),
        None => (s.strip_suffix('s')?, std::time::Duration::from_secs),
    };
    n.parse().ok().map(unit)
}

/// `4194304`, `4m`, `64K`, `1g`: a byte count of at least 1.
fn parse_size(s: &str) -> Result<u64, String> {
    let t = s.trim();
    let (digits, mul) = match t.char_indices().last() {
        Some((i, c)) if c.is_ascii_alphabetic() => (
            &t[..i],
            match c.to_ascii_lowercase() {
                'k' => 1u64 << 10,
                'm' => 1 << 20,
                'g' => 1 << 30,
                _ => return Err(format!("`{s}`: unknown suffix `{c}`, expected k, m or g")),
            },
        ),
        _ => (t, 1),
    };
    let n: u64 = digits
        .parse()
        .map_err(|_| format!("`{s}` is not a size: expected bytes with an optional k, m or g"))?;
    match n.checked_mul(mul) {
        Some(0) => Err("the threshold must be at least 1 byte".into()),
        Some(b) => Ok(b),
        None => Err(format!("`{s}` is too large")),
    }
}

/// `--init-unset`, `--init-x`: `0`, `1`, `random` (a seed of its own) or `random:SEED`.
pub(crate) fn parse_fill(s: &str) -> Result<yavs_logic::start::Fill, String> {
    use yavs_logic::start::Fill;
    let t = s.trim();
    match t {
        "0" => return Ok(Fill::Zero),
        "1" => return Ok(Fill::One),
        "random" => return Ok(Fill::Random(fresh_seed())),
        _ => {}
    }
    if let Some(n) = t.strip_prefix("random:") {
        return n.parse().map(Fill::Random).map_err(|_| {
            format!(
                "`{n}` is not a seed: give a whole number from 0 to 2**64 - 1, such as `random:42`"
            )
        });
    }
    let hint =
        yavs_diag::suggest::tail(&t.to_lowercase(), "value", ["0", "1", "random"].into_iter());
    Err(format!(
        "`{s}` is not a start value: give `0`, `1`, `random` or `random:SEED`{hint}"
    ))
}

/// `0`, `1` or `random`: what of a start value the compiled code and its cache key may depend on.
fn fill_kind(f: yavs_logic::start::Fill) -> &'static str {
    match f {
        yavs_logic::start::Fill::Zero => "0",
        yavs_logic::start::Fill::One => "1",
        yavs_logic::start::Fill::Random(_) => "random",
    }
}

/// A seed for `random` without one: different in each run.
fn fresh_seed() -> u64 {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let s = yavs_logic::start::salt(&[&t.to_le_bytes(), &std::process::id().to_le_bytes()]);
    // Short enough to type again.
    s % 1_000_000_000
}

/// `--threads`: a fixed number, or `auto` (`crate::threads`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Threads {
    N(usize),
    Auto,
}

impl Threads {
    /// The most threads the run may use.
    fn count(self) -> usize {
        match self {
            Threads::N(n) => n,
            Threads::Auto => crate::threads::MAX,
        }
    }
}

fn parse_threads(s: &str) -> Result<Threads, String> {
    match s.trim().parse::<usize>() {
        Ok(0) => Err("the number of threads must be at least 1".into()),
        Ok(n) => Ok(Threads::N(n)),
        Err(_) if s.trim() == "auto" => Ok(Threads::Auto),
        Err(_) => Err(format!(
            "`{s}` is not a number of threads: give a whole number of at least 1, such as `--threads=4`, or `auto`"
        )),
    }
}

fn parse_max_deltas(s: &str) -> Result<u32, String> {
    match s.trim().parse::<u32>() {
        Ok(0) => Err("the limit must be at least 1".into()),
        Ok(n) => Ok(n),
        Err(_) => Err(format!(
            "`{s}` is not a number of delta cycles: give a whole number of at least 1"
        )),
    }
}

fn heat(s: &str) -> Result<[u32; 3], String> {
    let v: Vec<u32> = s
        .split(',')
        .map(|v| {
            v.trim()
                .parse::<u32>()
                .map_err(|_| format!("`{v}` is not a whole number"))
        })
        .collect::<Result<_, _>>()?;
    v.try_into()
        .map_err(|_| format!("expected BASE,PER_INSTR,PERIOD, found `{s}`"))
}

fn plusarg(s: &str) -> Result<String, String> {
    if s.starts_with('+') && s.len() > 1 {
        Ok(s.to_string())
    } else {
        Err(format!("expected +NAME or +NAME=VALUE, found `{s}`"))
    }
}

/// The letters of `--cov=LETTERS`, with the kind each selects.
const COV_LETTERS: [(char, CovKindArg); 8] = [
    ('s', CovKindArg::Statement),
    ('b', CovKindArg::Branch),
    ('c', CovKindArg::Condition),
    ('e', CovKindArg::Expression),
    ('t', CovKindArg::Toggle),
    ('f', CovKindArg::Fsm),
    ('a', CovKindArg::Assert),
    ('m', CovKindArg::Combination),
];

impl CovKindArg {
    fn word(self) -> String {
        use clap::ValueEnum;
        let v = self.to_possible_value();
        v.map(|v| v.get_name().to_string()).unwrap_or_default()
    }
}

/// The table of coverage kinds, letter and word, for the notes of E0140.
fn cov_letter_table() -> String {
    let rows: Vec<String> = COV_LETTERS
        .iter()
        .map(|(l, k)| format!("  {l}  {}", k.word()))
        .collect();
    format!(
        "the kinds, as the letters of `--cov=LETTERS` or the words of `--cov-kind=LIST`:\n{}",
        rows.join("\n")
    )
}

impl RunArgs {
    /// Turns `--cov=LETTERS`, `--cov-kind` and `--cov-file` into the kinds to count (`cov_kind`)
    /// and the database path (`cov`), before the run starts. No kind is on by default: coverage
    /// on without a kind, a letter that is none, or `--cov-file` and the like with coverage off
    /// are E0140.
    fn resolve_cov(&mut self) -> Result<(), Box<Diagnostic>> {
        let err = |m: String| Diagnostic::error("E0140", m);
        let example = "for example `--cov=sbt`, or `--cov-kind=statement,branch,toggle`";
        let kinds = match (self.cov.take(), self.cov_kind.is_empty()) {
            (Some(_), false) => {
                return Err(Box::new(
                    err("`--cov` and `--cov-kind` both select the coverage kinds".into())
                        .with_help(
                            "give the kinds once: `--cov=LETTERS`, or `--cov-kind=LIST` with no `--cov`",
                        ),
                ));
            }
            (Some(l), true) if l.is_empty() => {
                return Err(Box::new(
                    err("coverage was asked for, but no kind was selected".into())
                        .with_note("no kind is counted by default")
                        .with_note(cov_letter_table())
                        .with_help(example),
                ));
            }
            (Some(l), true) => {
                let mut kinds = Vec::new();
                for c in l.chars() {
                    let Some((_, k)) = COV_LETTERS.iter().find(|(x, _)| *x == c) else {
                        let words: Vec<String> =
                            COV_LETTERS.iter().map(|(_, k)| k.word()).collect();
                        let close = if words.contains(&l) {
                            Some(format!("`{l}` is a coverage kind"))
                        } else {
                            let cands = words.iter().map(|w| (w.as_str(), w.as_str()));
                            yavs_diag::suggest::suggest(&l, "kind", cands)
                        };
                        let mut d = err(format!(
                            "`{c}` in `--cov={l}` is not a coverage kind letter"
                        ))
                        .with_note(cov_letter_table())
                        .with_help(
                            "the coverage database file goes in `--cov-file=FILE`, not in `--cov`",
                        );
                        if let Some(h) = close {
                            d = d.with_help(format!("{h}; words go in `--cov-kind=LIST`"));
                        }
                        return Err(Box::new(d.with_help(example)));
                    };
                    kinds.push(*k);
                }
                kinds
            }
            (None, false) => std::mem::take(&mut self.cov_kind),
            (None, true) => {
                let off = |what: &str| {
                    Box::new(
                        err(format!("{what} needs coverage on, and none is"))
                            .with_help(format!("add `--cov=LETTERS` ({example})")),
                    )
                };
                if self.cov_file.is_some() {
                    return Err(off("`--cov-file`"));
                }
                if self.cov_embed_sources {
                    return Err(off("`--cov-embed-sources`"));
                }
                return Ok(());
            }
        };
        self.cov = Some(self.cov_file.take().unwrap_or_else(|| "yavs.ycov".into()));
        self.cov_kind = kinds;
        Ok(())
    }

    /// Whether the run goes through the debug server: a client or the console drives it.
    fn debugged(&self) -> bool {
        self.dap.is_some() || self.interactive || !self.do_commands.is_empty()
    }

    /// Whether cycle mode analyses the design: `--cycle` or `--cycle-strict`.
    fn cycle_on(&self) -> bool {
        self.cycle.is_some() || self.cycle_strict.is_some()
    }

    /// The cycle scope asked for (A64): without PATH the design under test under `--two-state`,
    /// else the whole design (A76: the most processes join).
    fn cycle_scope(&self) -> Option<yavs_elab::ScopeReq> {
        match scope_req(self.cycle.as_ref().or(self.cycle_strict.as_ref())) {
            Some(yavs_elab::ScopeReq::Auto) if self.two_state.is_none() => {
                Some(yavs_elab::ScopeReq::Whole)
            }
            r => r,
        }
    }

    /// The `--two-state` scope asked for.
    fn two_scope(&self) -> Option<yavs_elab::ScopeReq> {
        scope_req(self.two_state.as_ref())
    }

    /// The option `--cycle` cannot be used with: it shows, counts or changes signals or variables
    /// inside the region. Left allowed: `--wave` and `--surfer` (the region exports what it records,
    /// A52),
    /// `--profile` (samples the interpreter, so the region's time is one entry of the kernel),
    /// `--assert-summary` (counts the asserts that run, and the region drops its own),
    /// `--shuffle`, `--hang-report`, `--time-report`; the other `--wave-*` options.
    fn not_with_cycle(&self) -> Option<&'static str> {
        if self.debugged() {
            Some("a debug session")
        } else if self.wave.is_some() && self.wave_variables {
            Some("`--wave-variables`")
        } else if self.cov.is_some() {
            Some("`--cov`")
        } else if !self.vhpi.is_empty() {
            Some("`--vhpi`")
        } else if self.activity.is_some() {
            Some("`--activity`")
        } else {
            None
        }
    }

    /// Whether the wave file holds variables: asked for, or a debug session, where `wave add` of a
    /// variable then has its history since time 0.
    fn wave_vars(&self) -> bool {
        self.wave.is_some() && (self.wave_variables || self.debugged())
    }

    /// Why `vhpi_control(vhpiReset)` cannot work in this run (#832): these keep what happened so
    /// far outside the simulation.
    fn no_vhpi_reset(&self) -> Option<String> {
        let option = if self.debugged() {
            "a debug session"
        } else if self.wave.is_some() {
            "`--wave`"
        } else if self.cov.is_some() {
            "`--cov`"
        } else if self.profile.is_some() {
            "`--profile`"
        } else if self.activity.is_some() {
            "`--activity`"
        } else if self.assert_summary {
            "`--assert-summary`"
        } else {
            return None;
        };
        Some(format!(
            "not with {option}, which reports on the whole run: run without it"
        ))
    }

    /// The tier of this run: the one asked for, else `auto` where it is built in and nothing
    /// needs the interpreter alone (a debugger reads frame slots).
    pub(crate) fn tier(&self) -> TierArg {
        let compiled = cfg!(feature = "clift");
        let t = self.tier.unwrap_or(if compiled && !self.debugged() {
            TierArg::Auto
        } else {
            TierArg::Interp
        });
        // `auto` is the tier-up policy with Cranelift (user, 2026-10-24; LLVM removed 2026-11-08).
        if t == TierArg::Auto && compiled {
            TierArg::CliftAuto
        } else {
            t
        }
    }
}

#[cfg_attr(test, derive(Debug))]
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum TierArg {
    /// The interpreter alone.
    Interp,
    /// Removed with the LLVM tier (user, 2026-11-08): kept hidden so that asking for it is a
    /// clear error (`removed_tier`), not an unknown value.
    #[value(hide = true)]
    Llvm,
    /// The interpreter, and the functions that become hot compiled during the run.
    Auto,
    /// Cranelift: every function before time 0 (the `clift` feature).
    Clift,
    /// Cranelift: the functions that become hot, during the run.
    CliftAuto,
    /// Removed with the LLVM tier, like `Llvm`.
    #[value(hide = true)]
    Auto3,
}

#[cfg_attr(test, derive(Debug))]
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum TierCompileArg {
    /// The run waits while a function compiles.
    Wait,
    /// A thread of its own compiles alongside the run, at the lowest priority.
    Background,
}

#[cfg_attr(test, derive(Debug))]
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CovKindArg {
    /// Each statement executed.
    Statement,
    /// Each arm of `if`, `case`, conditional and selected assignments, and loop bodies.
    Branch,
    /// The 0 to 1 and 1 to 0 changes of every `bit` and `std_ulogic` scalar of signals and ports.
    Toggle,
    /// Each input and value of conditions with two or more inputs, `wait until` included.
    Condition,
    /// The same for the conditions of `assert`. A row that fails the assertion is hit only by a
    /// failing run, so these rows are asked for apart; they report as conditions.
    Assert,
    /// The same for the logic expression assigned to a signal or variable.
    Expression,
    /// Each combination of the inputs of conditions and logic expressions that can occur
    /// (an input a short-circuit operator skips counts as not evaluated, not as false).
    Combination,
    /// Each state a state machine reached and each transition it took, per instance.
    Fsm,
}

#[cfg_attr(test, derive(Debug))]
#[derive(Clone, Copy, clap::ValueEnum)]
pub enum SeverityArg {
    Note,
    Warning,
    Error,
    Failure,
}

/// The elaborated design, or the exit code of the failed stage.
#[allow(clippy::too_many_arguments)]
fn elaborate(
    c: &Common,
    lowering: yavs_elab::LowerOptions,
    compile_all: bool,
    collapse_ports: bool,
    keep_values: bool,
    values: Option<yavs_elab::ValuesHook>,
    (two_state, cycle_scope): (Option<yavs_elab::ScopeReq>, Option<yavs_elab::ScopeReq>),
    format: MessageFormat,
    color: bool,
    encoding: yavs_syntax::Encoding,
) -> Result<(Out, Db, yavs_elab::Elaborated), (Out, u8)> {
    let mut out = Out::new(format, color);
    let none = SourceMap::default();
    let mut libs = Libraries::new();
    for spec in std::iter::once(&c.work).chain(&c.maps) {
        let name = spec
            .split(':')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let r = if name == "std" || name == "ieee" {
            Err(Box::new(
                Diagnostic::error("E0102", format!("library `{name}` is provided by yavs"))
                    .with_help("remove the `std`/`ieee` mapping; yavs resolves them itself"),
            ))
        } else {
            libs.add_spec(spec)
        };
        if let Err(d) = r {
            out.emit(&none, &d);
            return Err((out, 2));
        }
    }
    if let Err(d) = out.set_warn(&c.warn) {
        out.emit(&none, &d);
        return Err((out, 2));
    }
    let (work, _) = c.work.split_once(':').expect("checked by add_spec");
    let work = yavs_lib::fold(work);
    // The closure of TOP: an architecture, an entity (with its latest architecture) or a
    // configuration.
    let refs: Vec<UnitRef> = match c.top.split_once('.') {
        Some((e, a)) => vec![UnitRef::new(
            &work,
            UnitKind::Architecture,
            &format!("{}/{}", yavs_lib::fold(e), yavs_lib::fold(a)),
        )],
        None => vec![
            UnitRef::new(&work, UnitKind::Entity, &c.top),
            UnitRef::new(&work, UnitKind::Configuration, &c.top),
        ],
    };
    let mut files = Err(None);
    // A top level that is not in the library: `L0031` for the top itself, without the "needed by"
    // note of a missing dependency.
    let miss = |d: &Diagnostic| d.code == "L0031" && d.notes.is_empty();
    for r in &refs {
        match yavs_lib::closure(&libs, r) {
            Ok(f) => {
                files = Ok(f);
                break;
            }
            Err(d) => match &files {
                Err(None) => files = Err(Some(d)),
                // The first miss stays; a real failure (a changed or unreadable source file, a
                // cycle, a missing dependency) is never reported in place of it or hidden by a
                // later miss.
                Err(Some(p)) if miss(p) && !miss(&d) => files = Err(Some(d)),
                Err(Some(_)) => {}
                Ok(_) => {}
            },
        }
    }
    let files = match files {
        Ok(f) => f,
        Err(d) => {
            let d = match d {
                Some(d) if miss(&d) => top_not_found(&c.top, &work, *d),
                Some(d) => d,
                None => Box::new(Diagnostic::error("E0104", "no top level")),
            };
            out.emit(&none, &d);
            return Err((out, 2));
        }
    };
    let rev = match c.std {
        Some(StdArg::V1993) => LangRev::Vhdl1993,
        Some(StdArg::V2008) => LangRev::Vhdl2008,
        Some(StdArg::V2019) => LangRev::Vhdl2019,
        // The newest standard recorded in the closure (cli-contract section 2).
        None if files.iter().any(|f| f.std == "2019") => LangRev::Vhdl2019,
        None if files.iter().any(|f| f.std == "2008") => LangRev::Vhdl2008,
        None if !files.is_empty() => LangRev::Vhdl1993,
        None => LangRev::Vhdl2008,
    };
    let mut opts = Options::new(rev, yavs_sem::default_stdlib());
    opts.libraries = libs;
    opts.relaxed = c.relaxed;
    opts.cov_directives = lowering.cov_directives;
    opts.psl = c.psl;
    opts.defines = c.defines.clone();
    opts.encoding = encoding;
    let work_dir = c.work.split_once(':').map_or("", |(_, d)| d);
    let shared = match crate::cache::shared_std_dir(c.std_cache.as_deref()) {
        Ok(d) => d,
        Err(d) if !c.no_cache => {
            out.emit(&none, &d);
            return Err((out, 2));
        }
        Err(_) => None,
    };
    let (mut db, analyzed) = crate::cache::analyze_closure(
        opts,
        &files,
        work_dir.as_ref(),
        shared.as_deref(),
        !c.no_cache,
        !compile_all,
    );
    let diags = db.take_diagnostics();
    for d in &diags {
        out.emit(&db.sources, d);
    }
    if analyzed.is_err() || out.errors > 0 {
        return Err((out, 2));
    }
    coverage_directives(&mut out, &db, &lowering);
    if out.errors > 0 {
        return Err((out, 2));
    }
    crate::timing::mark("analyze");
    let r = yavs_elab::find_top(&mut db, &work, &c.top).and_then(|t| {
        let cfg = yavs_elab::ElabConfig {
            collapse_ports: collapse_ports && !c.no_collapse_ports,
            // Hidden test aid: `YAVS_PACKS=off` gives every leaf a kernel signal of its own.
            packs: std::env::var("YAVS_PACKS").map_or(true, |v| v != "off"),
            keep_values,
            values,
            init_unset: yavs_logic::start::unset(),
            init_x: yavs_logic::start::x().is_some(),
            // The design under test is found by cycle mode's checker (A64).
            detect: [&two_state, &cycle_scope]
                .contains(&&Some(yavs_elab::ScopeReq::Auto))
                .then(|| yavs_elab::DetectHook(std::sync::Arc::new(yavs_cycle::detect_cached))),
            two_state,
            cycle_scope,
            ..yavs_elab::ElabConfig::default()
        };
        yavs_elab::elaborate(&mut db, t, &c.generics, &cfg)
    });
    match r {
        Ok(mut e) => {
            for d in &e.warnings {
                out.emit(&db.sources, d);
            }
            let lowered = e.lower_with(&mut db, lowering);
            // The closure's entries are stored: runs waiting for them go on.
            if let Some(s) = db.stages() {
                s.made();
            }
            if let Err(ds) = lowered {
                for d in &ds {
                    out.emit(&db.sources, d);
                }
                return Err((out, 2));
            }
            if out.errors > 0 {
                return Err((out, 2));
            }
            crate::timing::mark("elaborate");
            Ok((out, db, e))
        }
        Err(ds) => {
            for d in &ds {
                out.emit(&db.sources, d);
            }
            Err((out, 2))
        }
    }
}

/// Say that the in-source coverage directives are left out (`--coverage-directives=ignore`), or,
/// when combinations are measured, warn about the decisions that cannot be. Their checks ran with
/// the analysis (`cache.rs`), whether or not coverage is collected.
fn coverage_directives(out: &mut Out, db: &Db, lowering: &yavs_elab::LowerOptions) {
    if !lowering.cov_directives {
        if let n @ 1.. = yavs_elab::covdir::count(db) {
            out.emit(
                &db.sources,
                &Diagnostic::new(
                    yavs_diag::Severity::Note,
                    "",
                    format!(
                        "`--coverage-directives=ignore`: {n} `-- yavs coverage exclude` directive{} left out, none checked or applied",
                        if n == 1 { "" } else { "s" }
                    ),
                ),
            );
        }
    } else if lowering.cov_combination {
        for d in yavs_elab::covdir::unmeasured_all(db) {
            out.emit(&db.sources, &d);
        }
    }
}

/// `E0104`: TOP names no entity, architecture or configuration of the work library. `miss` is
/// the library layer's `L0031` for it, whose help says what the library holds.
fn top_not_found(top: &str, work: &str, miss: Diagnostic) -> Box<Diagnostic> {
    let mut d = Diagnostic::error(
        "E0104",
        format!("top level `{top}` not found in library `{work}`"),
    );
    match top.split_once('.') {
        Some((e, a)) => {
            d = d.with_note(format!(
                "no architecture `{a}` of entity `{e}` in the library"
            ));
            if yavs_lib::fold(e) == work {
                d = d.with_help(format!(
                    "TOP has no library prefix: write `{a}` or `{a}.ARCH` for an entity or \
                     configuration of the work library"
                ));
            }
        }
        None => {
            d = d.with_note("neither an entity nor a configuration of that name is in the library");
        }
    }
    for h in miss.help {
        d = d.with_help(h);
    }
    Box::new(d)
}

/// The library and the argument layout of a `--load` value, `LIB[:args=LAYOUT]`.
fn load_value(value: &str) -> Result<(&str, yavs_vhpi::ArgLayout), Box<Diagnostic>> {
    use yavs_vhpi::ArgLayout;
    Ok(match value.rsplit_once(":args=") {
        None => (value, ArgLayout::Length),
        Some((lib, "length")) => (lib, ArgLayout::Length),
        Some((lib, "fat-pointer")) => (lib, ArgLayout::FatPointer),
        Some((_, other)) => {
            let key = other.to_ascii_lowercase();
            let layouts = ["length", "fat-pointer"].map(|l| (l, l));
            let mut d = Diagnostic::error(
                "E0136",
                format!("unknown argument layout `{other}` in `--load={value}`"),
            );
            if let Some(h) = yavs_sem::suggest::suggest(&key, "layout", layouts.into_iter()) {
                d = d.with_help(h);
            }
            return Err(Box::new(d.with_help(
                "the layouts are `length` (the default) and `fat-pointer`",
            )));
        }
    })
}

/// Loads the `--load` libraries, before elaboration: a signal's initial value may call them.
fn load_libraries(load: &[String]) -> Result<Vec<yavs_vhpi::ForeignLib>, Box<Diagnostic>> {
    let mut libs = Vec::new();
    for l in load {
        let (path, layout) = load_value(l)?;
        let lib = yavs_vhpi::load_foreign(path.as_ref(), layout).map_err(|err| {
            let d = Diagnostic::error("E0106", format!("cannot load library `{path}` (`--load`)"));
            Box::new(match err {
                yavs_vhpi::LoadError::NotFound { tried, .. } => {
                    d.with_note(format!("no such file: {}", tried.display()))
                }
                yavs_vhpi::LoadError::Open { tried, os, .. } => d
                    .with_note(format!("tried {tried}"))
                    .with_note(format!("the OS loader said: {os}"))
                    .with_help(
                        "check that the library matches yavs's architecture and that its own \
                         dependencies are on the library search path",
                    ),
                yavs_vhpi::LoadError::NoEntry { .. } => d,
            })
        })?;
        libs.push(lib);
    }
    Ok(libs)
}

/// Loads the `--load` libraries and makes elaboration-time calls of foreign subprograms use them.
fn install_foreign(load: &[String]) -> Result<Vec<yavs_vhpi::ForeignLib>, Box<Diagnostic>> {
    let libs = load_libraries(load)?;
    if !libs.is_empty() {
        let libs = libs.clone();
        yavs_interp::set_foreign_binder(std::sync::Arc::new(move |x| {
            let f = yavs_vhpi::bind_foreign(&libs, &x.symbol, |l| x.signature(l))?;
            Some(
                f.map_err(|e| e.to_string())
                    .and_then(|f| x.unsupported_in(f.layout()).map_or(Ok(f), Err)),
            )
        }));
    }
    Ok(libs)
}

/// Binds every foreign subprogram of the program to its symbol: in the libraries in order, then
/// in the executable (ir.md 1.7).
fn bind_foreign(
    libs: &[yavs_vhpi::ForeignLib],
    e: &mut yavs_elab::Elaborated,
    out: &mut Out,
) -> Result<(), Box<Diagnostic>> {
    let Some(ir) = e.ir.as_mut() else {
        return Ok(());
    };
    let searched = libs
        .iter()
        .map(|l| format!("`{}`, ", l.path.display()))
        .collect::<String>()
        + "the yavs executable";
    ir.foreign_searched = searched.clone();
    for (id, x) in ir.program.foreign.iter() {
        if let Some(m) = &x.model {
            match yavs_vhpi::foreign_model(&m.library, &m.model, x.ret.is_some()) {
                Ok(Some(h)) => ir.models.push((id, h)),
                Err(err) => {
                    return Err(Box::new(Diagnostic::error(
                        "E0107",
                        format!("foreign subprogram `{}` cannot be called: {err}", x.name),
                    )));
                }
                // Warn early, fail at the call, as for a missing VHPIDIRECT symbol.
                Ok(None) => out.emit(
                    &SourceMap::default(),
                    &Diagnostic::warning(
                        "W0108",
                        format!(
                            "VHPI model `{} {}` of foreign subprogram `{}` is not registered",
                            m.library, m.model, x.name
                        ),
                    )
                    .with_note("searched the plugins loaded with `--vhpi`")
                    .with_help(
                        "register it with `vhpi_register_foreignf` in a plugin given as \
                         `--vhpi=LIB`; calling the subprogram is an error (E0107)",
                    ),
                ),
            }
            continue;
        }
        match yavs_vhpi::bind_foreign(libs, &x.symbol, |layout| x.signature(layout)) {
            Some(Ok(f)) => {
                if let Some(err) = x.unsupported_in(f.layout()) {
                    return Err(Box::new(Diagnostic::error(
                        "E0107",
                        format!("foreign subprogram `{}` cannot be called: {err}", x.name),
                    )));
                }
                ir.foreign.push((id, f));
            }
            Some(Err(err)) => {
                return Err(Box::new(Diagnostic::error(
                    "E0107",
                    format!("foreign subprogram `{}` cannot be called: {err}", x.name),
                )));
            }
            // Warn early, fail at the call (decisions.md "Foreign subprograms and `--load`").
            None => out.emit(
                &SourceMap::default(),
                &Diagnostic::warning(
                    "W0108",
                    format!(
                        "symbol `{}` of foreign subprogram `{}` is not defined",
                        x.symbol, x.name
                    ),
                )
                .with_note(format!("searched {searched}"))
                .with_help(
                    "load the shared library that defines it with `--load=LIB`; calling the \
                     subprogram is an error (E0107)",
                ),
            ),
        }
    }
    Ok(())
}

/// What an object of the hierarchy is, for `--print-hierarchy`: `signal`, `port in`, ...
fn object_kind(k: yavs_elab::ObjKind) -> String {
    use yavs_elab::ObjKind::*;
    let mode = |m: yavs_kernel::PortMode| match m {
        yavs_kernel::PortMode::In => "in",
        yavs_kernel::PortMode::Out => "out",
        yavs_kernel::PortMode::Inout => "inout",
        yavs_kernel::PortMode::Buffer => "buffer",
    };
    match k {
        Signal => "signal".into(),
        Port(m) => format!("port {}", mode(m)),
        ComponentPort(m) => format!("component port {}", mode(m)),
        Implicit => "implicit signal".into(),
    }
}

fn print_hierarchy(db: &Db, e: &yavs_elab::Elaborated) {
    use yavs_elab::Case;
    let what: std::collections::HashMap<_, _> = (e.procs.iter())
        .filter_map(|p| Some((p.scope, p.what.as_ref()?)))
        .collect();
    let mut s = String::new();
    for (i, sc) in e.hier.scopes.iter().enumerate() {
        let id = yavs_elab::ScopeId(i as u32);
        if matches!(sc.kind, yavs_elab::ScopeKind::Component { .. }) {
            continue;
        }
        let unlabelled = what.get(&id);
        match (unlabelled, sc.parent) {
            (Some(what), Some(region)) => {
                let region = e.hier.instance_name(region, db, Case::Original);
                s.push_str(&format!("{}.{what}", yavs_diag::dotted(&region)));
            }
            _ => s.push_str(&yavs_diag::dotted(&e.hier.instance_name(
                id,
                db,
                Case::Original,
            ))),
        }
        s.push('\n');
        for &o in &sc.objs {
            let l = e.nets.obj(o);
            s.push_str(&format!(
                "{}.{} ({})\n",
                e.hier.dotted(id),
                l.name.text,
                object_kind(l.kind)
            ));
        }
    }
    print!("{s}");
}

pub fn elab(
    a: Common,
    format: MessageFormat,
    color: bool,
    encoding: yavs_syntax::Encoding,
) -> ExitCode {
    // The libraries stay loaded until the process ends (a design's initial values call them).
    let _libs = match install_foreign(&a.load) {
        Ok(libs) => libs,
        Err(d) => {
            let mut out = Out::new(format, color);
            out.emit(&SourceMap::default(), &d);
            return out.finish(2);
        }
    };
    match elaborate(
        &a,
        yavs_elab::LowerOptions::default(),
        false,
        true,
        false,
        None,
        (None, None),
        format,
        color,
        encoding,
    ) {
        Ok((out, db, e)) => {
            if a.print_hierarchy {
                print_hierarchy(&db, &e);
            }
            std::mem::forget(db);
            out.finish(0)
        }
        Err((out, code)) => out.finish(code),
    }
}

/// Ends tier-up when the run is over (`AutoTier::stop`): `end` at the normal end, without
/// waiting for a function still compiling; on any other return the drop waits for it.
enum StopTierUp {
    #[cfg(feature = "clift")]
    Clift(std::sync::Arc<yavs_rt::AutoTier>),
}

impl StopTierUp {
    /// Exit with `code` at once if the compile thread is still busy, so the run never waits
    /// for compilation; with `keep_exit` (foreign libraries or VHPI plugins loaded, whose exit
    /// handlers must run) wait for it instead.
    #[allow(unused_variables)]
    fn end(self, code: u8, keep_exit: bool) {
        match &self {
            #[cfg(feature = "clift")]
            StopTierUp::Clift(t) => {
                if !t.stop(keep_exit) {
                    yavs_rt::exit_now(code);
                }
            }
            #[cfg(not(feature = "clift"))]
            _ => {}
        }
    }

    /// Starts the compile thread. It does not exist at first: a run of a few milliseconds ends
    /// before it would look at anything, and a thread is a twentieth of such a run. The helper
    /// thread of the signal handlers calls this after `START_AFTER` (`Handlers::after`).
    #[allow(unused_variables)]
    fn launcher(
        &self,
        format: MessageFormat,
        color: bool,
    ) -> (std::time::Duration, Arc<dyn Fn() + Send + Sync>) {
        match self {
            #[cfg(feature = "clift")]
            StopTierUp::Clift(t) => {
                let tier = t.clone();
                (
                    yavs_rt::START_AFTER,
                    Arc::new(move || {
                        if let Err(e) = tier.launch() {
                            crate::stdout::flush();
                            let d = Diagnostic::warning(
                                "W0117",
                                "cannot start the compile thread of `--tier=auto`",
                            )
                            .with_note(e.to_string());
                            eprint!(
                                "{}",
                                yavs_diag::render(&SourceMap::default(), &d, format, color)
                            );
                        }
                    }),
                )
            }
            #[cfg(not(feature = "clift"))]
            _ => unreachable!("no tier-up without a compiled tier"),
        }
    }
}

impl Drop for StopTierUp {
    fn drop(&mut self) {
        match self {
            #[cfg(feature = "clift")]
            StopTierUp::Clift(t) => {
                t.stop(true);
            }
            #[cfg(not(feature = "clift"))]
            _ => {}
        }
    }
}

/// The work library's compilation cache keeps the code Cranelift compiles (#481); not with
/// `--no-cache`.
#[cfg(feature = "clift")]
fn clift_cache(a: &RunArgs) {
    let work = a.common.work.split_once(':').map_or("", |(_, d)| d);
    if !a.common.no_cache && !work.is_empty() {
        yavs_clift::set_cache(Some(std::path::Path::new(work)));
        // Compiled code is looked up in the other libraries' stores too (`set_shared`).
        let canon = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| p.into());
        let own = canon(work);
        let mut dirs: Vec<std::path::PathBuf> = Vec::new();
        for (_, d) in a.common.maps.iter().filter_map(|m| m.split_once(':')) {
            let c = canon(d);
            if !d.is_empty() && c != own && !dirs.contains(&c) {
                dirs.push(c);
            }
        }
        yavs_clift::set_shared(&dirs.iter().map(|d| d.as_path()).collect::<Vec<_>>());
        // The run-to-run profile of the tier-up policy is of this command line (#754).
        yavs_rt::set_run_id(Some(&run_id(&a.common.generics)));
    }
}

/// `--tier=clift` (compile the program now) or `--tier=clift-auto` (start tier-up).
#[cfg(feature = "clift")]
fn use_clift(
    rt: &yavs_interp::Runtime,
    a: &RunArgs,
) -> Result<Option<StopTierUp>, Box<Diagnostic>> {
    clift_cache(a);
    let bug = |e: String| {
        Box::new(
            Diagnostic::error("E0121", "the Cranelift tier cannot compile the design")
                .with_note(e)
                .with_note("this is a bug in yavs"),
        )
    };
    if a.tier() == TierArg::Clift {
        let tier = yavs_clift::compile(&rt.prog, a.tier_max_size).map_err(bug)?;
        if a.verbose {
            for (f, why) in &tier.notes {
                let name = rt.prog.func(*f).map_or("?", |f| f.name.as_str());
                eprintln!("note: `{name}` stays interpreted under --tier=clift: {why}");
            }
            let n: usize = tier.interpreted.iter().map(|k| k.1).sum();
            let kinds: Vec<String> = tier
                .interpreted
                .iter()
                .map(|(k, c)| format!("{k} {c}"))
                .collect();
            eprintln!(
                "note: --tier=clift: {} functions ({} IR instructions) compiled in {} ms, {} instructions compiled, {n} executed by the interpreter ({})",
                tier.compiled(),
                tier.instrs,
                tier.compile_time.as_millis(),
                tier.inline,
                kinds.join(", ")
            );
            let (hits, stored) = yavs_clift::cache_stats();
            eprintln!(
                "note: --tier=clift: {hits} functions linked from the compilation cache, {stored} compiled and stored"
            );
            eprintln!(
                "note: --tier=clift: calls to the runtime {}",
                yavs_clift::runtime_calls()
            );
            // Per function size class: count, mean and slowest translation time.
            for (lo, hi) in [(0, 64), (64, 256), (256, 1024), (1024, usize::MAX)] {
                let ts: Vec<_> = tier
                    .times
                    .iter()
                    .filter(|t| (lo..hi).contains(&t.0))
                    .collect();
                if let Some(max) = ts.iter().map(|t| t.1).max() {
                    let sum: std::time::Duration = ts.iter().map(|t| t.1).sum();
                    let ir: usize = ts.iter().map(|t| t.0).sum();
                    eprintln!(
                        "note: --tier=clift: {lo}..{hi} IR instructions: {} functions, {} IR instructions, mean {} us, max {} us",
                        ts.len(),
                        ir,
                        (sum / ts.len() as u32).as_micros(),
                        max.as_micros()
                    );
                }
            }
        }
        rt.set_tier(std::sync::Arc::new(tier));
        return Ok(None);
    }
    // The tier-up policy of `--tier=auto` with Cranelift as its only code generator.
    let heat = a
        .tier_heat
        .map_or(yavs_rt::Heat::DEFAULT, |[base, per_instr, period]| {
            yavs_rt::Heat {
                base,
                per_instr,
                period,
                budget: 0,
            }
        });
    let prog = rt.prog.clone();
    let verbose = a.verbose;
    let note: yavs_rt::Note = Box::new(move |f, why| {
        if !verbose {
            return;
        }
        let name = prog.func(f).map_or("?", |f| f.name.as_str());
        let n = prog.func(f).map_or(0, |f| f.code.len());
        match why {
            Ok(t) => eprintln!(
                "note: `{name}` ({n} IR instructions) is hot: compiled by --tier=clift-auto in {} us",
                t.as_micros()
            ),
            Err(why) => eprintln!("note: `{name}` is hot but stays interpreted: {why}"),
        }
    });
    let first = yavs_clift::First::new().map_err(bug)?;
    let t =
        yavs_rt::AutoTier::start_deferred_with(rt, a.tier_max_size, heat, note, Box::new(first))
            .map_err(|e| bug(e.to_string()))?;
    Ok(Some(StopTierUp::Clift(t)))
}

/// A name for this run in the profiles of `--tier=auto` and `--threads=auto`: a digest of the
/// command line with its response files read (`run_digest`).
fn run_id(generics: &[(String, String)]) -> String {
    let args = crate::ARGS
        .get()
        .map_or(&[][..], |a| a.get(1..).unwrap_or_default());
    format!("{:016x}", run_digest(args, generics))
}

/// The digest of `run_id`: `args` (after the program name), where the argument that gives a
/// `runner_cfg` generic counts without the fields a test runner makes new in every run, `seed`
/// and `output path`. The test cases, testbench and every other argument still tell runs apart.
fn run_digest(args: &[String], generics: &[(String, String)]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    let cfgs: Vec<&str> = generics
        .iter()
        .filter(|(n, v)| n.eq_ignore_ascii_case("runner_cfg") && !v.is_empty())
        .map(|(_, v)| v.as_str())
        .collect();
    for a in args {
        match cfgs.iter().find(|v| a.ends_with(**v)) {
            Some(v) => {
                a[..a.len() - v.len()].hash(&mut h);
                cfg_fields(v)
                    .iter()
                    .filter(|(k, _)| k != "seed" && k != "output path")
                    .for_each(|f| f.hash(&mut h));
            }
            None => a.hash(&mut h),
        }
    }
    h.finish()
}

#[test]
fn a_run_id_leaves_out_the_seed_and_output_path_of_runner_cfg() {
    let cfg = |test: &str, seed: &str, out: &str| {
        format!("enabled_test_cases : {test},output path : {out},seed : {seed},tb path : C::/tb/")
    };
    // The arguments, and the generics they give as the CLI parses them.
    let id = |args: &[&str], g: &[(&str, &str)]| {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let g: Vec<(String, String)> = g
            .iter()
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect();
        run_digest(&args, &g)
    };
    let one = |c: &str| {
        id(
            &["--threads=auto", "tb", &format!("-grunner_cfg={c}")],
            &[("runner_cfg", c)],
        )
    };
    let a = cfg("lib.tb.a", "1111", "C::/o1/");
    assert_eq!(one(&cfg("lib.tb.a", "2222", "C::/o2/")), one(&a));
    assert_ne!(
        one(&cfg("lib.tb.b", "1111", "C::/o1/")),
        one(&a),
        "another test case"
    );
    assert_ne!(
        one(&a.replace("C::/tb/", "C::/tb2/")),
        one(&a),
        "another testbench"
    );
    let g = [("runner_cfg", a.as_str()), ("w", "8")];
    let ga = format!("-grunner_cfg={a}");
    assert_ne!(
        id(&["--threads=auto", "tb", &ga, "-gw=8"], &g),
        one(&a),
        "another generic"
    );
    assert_ne!(
        id(&["--threads=1", "tb", &ga], &g[..1]),
        one(&a),
        "another argument"
    );
    // The two-argument form, the name in any case.
    let b = cfg("lib.tb.a", "3333", "/o3/");
    let two = |c: &str| {
        id(
            &["tb", "-g", &format!("RUNNER_CFG={c}")],
            &[("RUNNER_CFG", c)],
        )
    };
    assert_eq!(two(&b), two(&b.replace("3333", "4")));
}

/// Set up the compiled tier (`--tier`): compile the program now or start tier-up, stopped when
/// the returned guard drops.
fn use_tier(
    rt: Option<&yavs_interp::Runtime>,
    a: &RunArgs,
) -> Result<Option<StopTierUp>, Box<Diagnostic>> {
    let t = tier_of(rt, a)?;
    #[cfg(feature = "clift")]
    if let Some(StopTierUp::Clift(t)) = &t {
        t.set_compile(match a.tier_compile {
            TierCompileArg::Wait => yavs_rt::Compile::Wait,
            TierCompileArg::Background => yavs_rt::Compile::Background,
        });
    }
    Ok(t)
}

fn tier_of(
    rt: Option<&yavs_interp::Runtime>,
    a: &RunArgs,
) -> Result<Option<StopTierUp>, Box<Diagnostic>> {
    if let Some(d) = removed_tier(a) {
        return Err(d);
    }
    if a.tier() == TierArg::Interp {
        return Ok(None);
    }
    #[cfg(feature = "clift")]
    return rt.map_or(Ok(None), |rt| use_clift(rt, a));
    #[cfg(not(feature = "clift"))]
    {
        let _ = rt;
        let name = clap::ValueEnum::to_possible_value(&a.tier()).map(|v| v.get_name().to_string());
        Err(Box::new(
            Diagnostic::error(
                "E0120",
                format!(
                    "`--tier={}` needs a yavs built with the Cranelift tier",
                    name.unwrap_or_default()
                ),
            )
            .with_note("this yavs was built without the `clift` cargo feature")
            .with_help(
                "use `--tier=interp`, or install a yavs release archive or build yavs with \
                 `--features clift`",
            ),
        ))
    }
}

/// `--tier=llvm` and `--tier=auto3`, removed with the LLVM tier (user, 2026-11-08): E0120.
fn removed_tier(a: &RunArgs) -> Option<Box<Diagnostic>> {
    let name = match a.tier() {
        TierArg::Llvm => "llvm",
        TierArg::Auto3 => "auto3",
        _ => return None,
    };
    Some(Box::new(
        Diagnostic::error(
            "E0120",
            format!("`--tier={name}` was removed together with the LLVM tier"),
        )
        .with_note("Cranelift is the compiled tier of yavs")
        .with_help(if cfg!(feature = "clift") {
            "use `--tier=auto` (the default), `--tier=clift` or `--tier=interp`"
        } else {
            "use `--tier=interp`, or install a yavs release archive or build yavs with \
             `--features clift` for the compiled tier"
        }),
    ))
}

/// Everything from the libraries to the design a run builds: the first time, and at each reload
/// of a console session.
fn prepare(
    a: &RunArgs,
    format: MessageFormat,
    color: bool,
    encoding: yavs_syntax::Encoding,
    lazy_pool: bool,
) -> Result<Prepared, (Out, u8)> {
    let kind = |k| a.cov.is_some() && a.cov_kind.contains(&k);
    let lowering_counters = kind(CovKindArg::Statement)
        || kind(CovKindArg::Branch)
        || kind(CovKindArg::Condition)
        || kind(CovKindArg::Assert)
        || kind(CovKindArg::Expression)
        || kind(CovKindArg::Combination);
    let lowering = yavs_elab::LowerOptions {
        coverage: kind(CovKindArg::Statement) || kind(CovKindArg::Branch),
        cov_condition: kind(CovKindArg::Condition),
        cov_assert: kind(CovKindArg::Assert),
        cov_expression: kind(CovKindArg::Expression),
        cov_combination: kind(CovKindArg::Combination),
        cov_directives: a.common.coverage_directives == DirectivesArg::Apply,
        no_asserts: a.no_asserts,
        init_unset: a.init_unset.is_some(),
        init_x: a.init_x.is_some(),
        two_state: a.two_state.is_some(),
        // A debugger or VHPI plugin may deposit metavalues into any signal.
        two_clean: !a.debugged() && a.vhpi.is_empty(),
        ..yavs_elab::LowerOptions::default()
    };
    // Read by elaboration, the lowering's natives and cycle mode.
    yavs_logic::start::set(a.init_unset, a.init_x);
    let libs = match install_foreign(&a.common.load) {
        Ok(libs) => libs,
        Err(d) => {
            let mut out = Out::new(format, color);
            out.emit(&SourceMap::default(), &d);
            return Err((out, 2));
        }
    };
    // A debugger or VHPI plugin may force or deposit any port: those runs keep ports apart.
    let collapse = !a.debugged() && a.vhpi.is_empty();
    let compile_all = a.tier() == TierArg::Clift;
    let work = a.common.work.split_once(':').map_or("", |(_, d)| d);
    let lib = (!a.common.no_cache && !work.is_empty()).then(|| std::path::Path::new(work));
    // What the command line asked that cycle mode's analysis and the search for the design
    // under test depend on. Not the library paths: a key names every file of the closure and
    // its library.
    let part = || {
        let c = &a.common;
        let part = format!(
            "{}|{}|{}|{:?}|{}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
            c.top,
            collapse && !c.no_collapse_ports,
            compile_all,
            lowering,
            a.resolution as u8,
            a.ieee_warnings.map(|w| w as u8),
            c.load,
            a.plusargs,
            a.source_map,
            a.two_scope(),
            a.cycle_scope(),
        ) + &format!(
            "|{:?}|{:?}",
            // The kind only: a seed is read when the run starts (A68).
            a.init_unset.map(fill_kind),
            a.init_x.map(fill_kind),
        );
        // `--wave` exports what it records (A52), so its selection is part of the key.
        match &a.wave {
            Some(_) => format!(
                "{part}|wave|{:?}|{:?}|{}",
                a.wave_include, a.wave_exclude, a.wave_max_array
            ),
            None => part,
        }
    };
    // The design under test (A64) is found by running cycle mode's checker on every process: a
    // warm run reads it from the work library's store.
    let auto = [a.two_scope(), a.cycle_scope()].contains(&Some(yavs_elab::ScopeReq::Auto));
    yavs_cycle::detect_cache(
        lib.filter(|_| auto),
        part().into_bytes(),
        a.common.generics.clone(),
    );
    // Cycle mode's analysis is kept in the work library's cycle store, keyed by what it depends
    // on: these options, besides the analysis, the generics it reads and the environment.
    let values = a.cycle_on().then(|| {
        yavs_cycle::analysis_cache(
            lib,
            part().into_bytes(),
            a.common.generics.clone(),
            a.cycle_strict.is_none() && a.cycle_report.is_none(),
        )
    });
    let (mut out, db, e) = elaborate(
        &a.common,
        lowering,
        compile_all,
        collapse,
        // Cycle mode lowers code that reads constants a plain run evaluates only when needed.
        a.cycle_on(),
        values.flatten(),
        (a.two_scope(), a.cycle_scope()),
        format,
        color,
        encoding,
    )?;
    // Plain `--two-state`: nothing reads the outside calls counted for the search's cache now.
    if !a.cycle_on() {
        yavs_interp::watch_outside(false);
    }
    if a.common.print_hierarchy {
        print_hierarchy(&db, &e);
    }
    if let Some(roots) = &e.scopes.auto {
        eprintln!("{}", dut_line(&e, roots));
        // A strict run checks a design: with none found it would check nothing (A76).
        if a.cycle_strict.as_ref().is_some_and(|p| p.is_empty()) && roots.is_empty() {
            let kids: Vec<String> = (e.hier.scope(yavs_elab::ScopeId(0)).children.iter())
                .filter(|&&c| {
                    matches!(
                        e.hier.scope(c).kind,
                        yavs_elab::ScopeKind::Instance { .. }
                            | yavs_elab::ScopeKind::Component { .. }
                    )
                })
                .map(|&c| e.scope_paths(&[c]).remove(0))
                .collect();
            let mut d = Diagnostic::error(
                yavs_cycle::codes::NO_DUT,
                "`--cycle-strict` found no design under test to check: no instance holds RTL",
            );
            d = match kids.first() {
                Some(k) => d
                    .with_note(format!(
                        "the instances of the top-level unit: {}",
                        kids.join(", ")
                    ))
                    .with_help(format!(
                        "give the scope as a path, such as `--cycle-strict={k}`"
                    )),
                None => d.with_help("give the scope as a path: `--cycle-strict=PATH`"),
            };
            out.emit(&SourceMap::default(), &d);
            return Err((out, 2));
        }
    }
    // Plain `--two-state`: cycle mode's own start-up line covers the region.
    if a.two_state.is_some()
        && !a.cycle_on()
        && let Some(line) = yavs_cycle::two_state_notice(&e)
    {
        eprintln!("{line}");
    }
    let none = SourceMap::default();
    let flag = if a.dap.is_some() {
        "--dap"
    } else {
        "--interactive"
    };
    let unsupported = |what: &str| {
        Diagnostic::error("E0199", format!("{what} is not implemented yet in yavs"))
            .with_note("this is a limitation of yavs, not an error in the design")
            .with_help(format!("run without `--cov` or without `{flag}`"))
    };
    if a.debugged() {
        // A debugger session runs the interpreter whatever `--tier` says, but a tier this build
        // lacks is E0120 as without `--dap` (#835): nothing is compiled, so no runtime is given.
        if let Err(d) = use_tier(None, a) {
            out.emit(&none, &d);
            return Err((out, 2));
        }
        if a.profile.is_some() {
            out.emit(
                &none,
                &Diagnostic::error(
                    "E0125",
                    format!("`--profile` cannot be combined with `{flag}`"),
                )
                .with_note("a stop at a breakpoint would be sampled as time in the stopped process")
                .with_help(format!("profile a run without `{flag}`")),
            );
            return Err((out, 2));
        }
        if a.cov.is_some() {
            out.emit(
                &none,
                &unsupported(&format!("`--cov` together with `{flag}`")),
            );
            return Err((out, 2));
        }
        if a.threads != Threads::N(1) {
            out.emit(
                &none,
                &Diagnostic::warning("W0109", format!("`--threads` is ignored with `{flag}`"))
                    .with_note("a stop inside a process needs the simulation on one thread"),
            );
        }
    }
    let resolution = match a.resolution {
        ResolutionArg::Fs => yavs_kernel::Unit::Fs,
        ResolutionArg::Ps => yavs_kernel::Unit::Ps,
        ResolutionArg::Ns => yavs_kernel::Unit::Ns,
        ResolutionArg::Us => yavs_kernel::Unit::Us,
        ResolutionArg::Ms => yavs_kernel::Unit::Ms,
        ResolutionArg::Sec => yavs_kernel::Unit::Sec,
    };
    // Plugins load after elaboration and before initialisation; a load failure is fatal.
    if !a.vhpi.is_empty() {
        yavs_vhpi::set_resolution(resolution);
        yavs_vhpi::set_design(&db, &e);
        let mut argv = vec!["yavs".to_string()];
        argv.extend(a.plusargs.iter().cloned());
        yavs_vhpi::set_argv(argv);
        yavs_vhpi::set_reset_refusal(a.no_vhpi_reset());
        yavs_vhpi::set_shuffle_seed(a.shuffle);
        for spec in &a.vhpi {
            let p: yavs_vhpi::PluginSpec = spec.parse().unwrap_or_else(|e| match e {});
            let loaded = yavs_vhpi::load(&p).map_err(|err| err.to_diagnostic());
            if let Err(d) = loaded {
                out.emit(&none, &d);
                return Err((out, 2));
            }
        }
    }
    if !a.vhpi.is_empty() {
        yavs_vhpi::start_of_elaboration();
    }
    // The models of VHPI foreign architectures run now, before the build (#330).
    let mut e = e;
    if !e.foreign_archs.is_empty() {
        match yavs_vhpi::elaborate_foreign(&e) {
            Ok(procs) => e.ext_procs = procs,
            Err(d) => {
                out.emit(&none, &d);
                return Err((out, 2));
            }
        }
    }
    let others_free = !a.debugged() && a.vhpi.is_empty();
    let observed_free = a.cov.is_none() && others_free;
    let cov_counters = lowering_counters;
    // Signals nothing asks the history of keep only each block's last event, unless
    // something observes the run; hidden test aid: `YAVS_LEAN_EVENTS=off` keeps all histories.
    if !observed_free || std::env::var("YAVS_LEAN_EVENTS").is_ok_and(|v| v == "off") {
        e.lean.clear();
        e.bare.clear();
    }
    // Hidden test aid: `YAVS_NO_HISTORY=off` keeps the history of every signal that is lean.
    if std::env::var("YAVS_NO_HISTORY").is_ok_and(|v| v == "off") {
        e.bare.clear();
    }
    // Hidden test aid: `YAVS_CODES=all` keeps the byte codes of every logic signal.
    if std::env::var("YAVS_CODES").is_ok_and(|v| v == "all") {
        e.no_codes.clear();
    }
    let idle_mode = std::env::var("YAVS_IDLE_SKIP").unwrap_or_default();
    let cfg = yavs_kernel::Config {
        threads: a.threads.count(),
        shuffle: a.shuffle,
        max_deltas: a.max_deltas,
        resolution,
        stop_severity: match a.exit_severity.unwrap_or(SeverityArg::Failure) {
            SeverityArg::Note => yavs_kernel::Severity::Note,
            SeverityArg::Warning => yavs_kernel::Severity::Warning,
            SeverityArg::Error => yavs_kernel::Severity::Error,
            SeverityArg::Failure => yavs_kernel::Severity::Failure,
        },
        // A process left suspended by its edge trigger would be visible to a debugger stepping
        // through it and to foreign callbacks. Coverage accepts it: the statement of a pure
        // edge test counts the activations at its edge only (#707).
        edge_triggers: !a.debugged() && a.vhpi.is_empty(),
        // Coverage keeps the count-neutral skips (user, 2026-10-24, #707): an unchanged assignment
        // queues no transaction under every kind, but the idle skip leaves activations out and
        // so is off when statement, branch, condition or expression counters count them.
        skip_unchanged: others_free && !db.facts().reads_activity,
        count_runs: std::env::var_os("YAVS_COUNTERS").is_some(),
        // Hidden switches for comparing runs: `YAVS_IDLE_SKIP=off` runs every activation,
        // `check` runs the ones the kernel would skip and fails when one does something else.
        idle_skip: idle_mode != "off" && !cov_counters,
        idle_check: idle_mode == "check",
        // `YAVS_WAKE_CHECK=1` checks each wake done when a value is finished against a scan of
        // the signal's waiters; a difference is an internal error.
        wake_check: std::env::var("YAVS_WAKE_CHECK").is_ok_and(|v| v == "1"),
        // `YAVS_CELLS=off` lists the exact runs of changed elements for every waited part.
        cells: !std::env::var("YAVS_CELLS").is_ok_and(|v| v == "off"),
        // `YAVS_POOL_ALL=1` hands every batch of two or more processes to the thread pool
        // (`--threads` above 1): the determinism runs exercise the pooled path with it.
        pool_all: std::env::var("YAVS_POOL_ALL").is_ok_and(|v| v == "1"),
        // Under a token server the worker threads start with the first token (#879); `auto`
        // starts them when a batch first goes to them.
        lazy_pool,
        auto: a.threads == Threads::Auto,
        // Hidden test aid: `YAVS_THREADS_FLIP=1` turns the threads of `auto` on and off at every
        // check, so the corpus runs see a decision change no output.
        auto_flip: std::env::var("YAVS_THREADS_FLIP").is_ok_and(|v| v == "1"),
    };
    if let Some(seed) = a.shuffle {
        out.emit(&none, &shuffle_note(seed));
    }
    if a.no_asserts {
        out.emit(&none, &no_asserts_note(&db, &e));
    }
    for d in init_notes(a.init_unset, a.init_x, e.unset_elems) {
        out.emit(&none, &d);
    }
    let stop = match &a.stop_time {
        None => yavs_kernel::Time::MAX,
        Some(t) => match parse_time(t) {
            Ok(t) => t,
            Err(m) => {
                // A bare number is the common mistake: say so instead of the parser's words.
                let bare = t.trim().chars().all(|c| c.is_ascii_digit() || c == '.');
                let d = Diagnostic::error("E0105", format!("invalid `--stop-time={t}`"));
                out.emit(
                    &none,
                    &if bare && !t.trim().is_empty() {
                        d.with_note("a time needs a unit")
                            .with_help("write the unit after the number, for example `--stop-time=10ns` (fs, ps, ns, us, ms, sec, min, hr)")
                    } else {
                        let d = d.with_note(m);
                        match time_unit_help(t) {
                            Some(h) => d.with_help(h),
                            None => d,
                        }
                    },
                );
                return Err((out, 2));
            }
        },
    };
    let mut e = e;
    let bound = bind_foreign(&libs, &mut e, &mut out);
    if let Err(d) = bound {
        out.emit(&none, &d);
    }
    if out.errors > 0 {
        return Err((out, 2));
    }
    if let Some(d) = yavs_elab::check_time_resolution(&db, cfg.resolution) {
        out.emit(&db.sources, &d);
        return Err((out, 2));
    }
    if !a.vhpi.is_empty() {
        yavs_vhpi::end_of_elaboration();
    }
    Ok(Prepared {
        out,
        db,
        e,
        cfg,
        stop,
    })
}

/// A console session's `reload`: the run's command line, these flags added, elaborated again.
fn reloader(
    argv: Vec<String>,
    format: MessageFormat,
    color: bool,
    encoding: yavs_syntax::Encoding,
) -> yavs_dap::ReloadFn {
    Box::new(move |extra| {
        let mut args = argv.clone();
        args.extend_from_slice(extra);
        let mut a = crate::run_args(&args)?;
        a.resolve_cov().map_err(|d| d.message)?;
        match prepare(&a, format, color, encoding, false) {
            Ok(p) => Ok(yavs_dap::Loaded {
                db: Arc::new(p.db),
                e: Arc::new(p.e),
                cfg: p.cfg,
                stop: p.stop,
            }),
            Err((out, code)) => {
                // The diagnostics are written; the debugger reports the failure, not an exit code.
                let _ = out.finish(code);
                Err("the design did not elaborate: the diagnostics are on standard error".into())
            }
        }
    })
}

/// The design of a run, ready to build.
struct Prepared {
    out: Out,
    db: yavs_sem::Db,
    e: yavs_elab::Elaborated,
    cfg: yavs_kernel::Config,
    stop: yavs_kernel::Time,
}

/// Warning W0118: the tokens are gone; the result of the run does not depend on them.
fn token_gone(why: String) -> Diagnostic {
    Diagnostic::warning(
        "W0118",
        format!(
            "the token server in `{}` cannot be used; the run goes on with one thread",
            crate::tokens::VAR
        ),
    )
    .with_note(why)
}

pub fn run(
    a: RunArgs,
    argv: Vec<String>,
    format: MessageFormat,
    color: bool,
    encoding: yavs_syntax::Encoding,
) -> ExitCode {
    let plugins = !a.vhpi.is_empty();
    let status = run_design(a, argv, format, color, encoding);
    if plugins {
        yavs_vhpi::end_of_tool();
    }
    status
}

fn run_design(
    mut a: RunArgs,
    argv: Vec<String>,
    format: MessageFormat,
    color: bool,
    encoding: yavs_syntax::Encoding,
) -> ExitCode {
    if let Err(d) = a.resolve_cov() {
        let mut out = Out::new(format, color);
        out.emit(&SourceMap::default(), &d);
        return out.finish(2);
    }
    // A removed tier fails before any work.
    if let Some(d) = removed_tier(&a) {
        let mut out = Out::new(format, color);
        out.emit(&SourceMap::default(), &d);
        return out.finish(2);
    }
    // `--cycle-report` modifies a cycle option (A64).
    if a.cycle_report.is_some() && !a.cycle_on() {
        let mut out = Out::new(format, color);
        out.emit(
            &SourceMap::default(),
            &Diagnostic::error(
                yavs_cycle::codes::REPORT_ALONE,
                "`--cycle-report` is given without `--cycle` or `--cycle-strict`",
            )
            .with_note("the report describes a cycle region, whose scope a cycle option sets")
            .with_help("add `--cycle` (the whole design) or `--cycle=PATH`, or `--cycle-strict`"),
        );
        return out.finish(2);
    }
    // A report file that cannot be written fails before any work.
    let mut report_file = None;
    if let Some(Some(path)) = &a.cycle_report {
        match std::fs::File::create(path) {
            Ok(f) => report_file = Some(f),
            Err(err) => {
                let mut out = Out::new(format, color);
                out.emit(
                    &SourceMap::default(),
                    &Diagnostic::error(
                        yavs_cycle::codes::REPORT_FILE,
                        format!("cannot write the cycle report file `{path}`"),
                    )
                    .with_note(err.to_string()),
                );
                return out.finish(2);
            }
        }
    }
    // Cycle mode cannot serve what observes or changes signals inside its region.
    if a.cycle_on()
        && let Some(option) = a.not_with_cycle()
    {
        let flag = if a.cycle_strict.is_some() {
            "--cycle-strict"
        } else {
            "--cycle"
        };
        let mut out = Out::new(format, color);
        out.emit(
            &SourceMap::default(),
            &Diagnostic::error(
                yavs_cycle::codes::NOT_WITH,
                format!("`{flag}` cannot be used with {option}"),
            )
            .with_note(
                "cycle mode keeps the signals inside its region in its own image, which this \
                 option would observe or change",
            )
            .with_help(format!("run without `{flag}`")),
        );
        return out.finish(2);
    }
    // `--surfer` without `--wave`: `<top>.fst` beside the work library directory.
    if a.surfer.is_some() && a.wave.is_none() {
        let dir = a.common.work.split_once(':').map_or("", |(_, d)| d);
        let unit = a.common.top.split(['.', '(']).next().unwrap_or_default();
        let dir = std::path::Path::new(dir).parent().unwrap_or("".as_ref());
        a.wave = Some(dir.join(format!("{unit}.fst")).display().to_string());
        a.wave_default = true;
    }
    if a.exit_on_stdin_close
        && a.dap != Some(yavs_dap::Transport::Stdio)
        && let Err(err) = exit_when_stdin_ends(!a.common.load.is_empty() || !a.vhpi.is_empty())
    {
        eprintln!("error: cannot watch standard input for `--exit-on-stdin-close`: {err}");
        return ExitCode::from(2);
    }
    // First: a token server that is not `<port>:<secret>` or refuses the secret stops the run before
    // any work; one that cannot be reached is a warning, below, and the run has one thread.
    let (tokens, token_warning) =
        match (a.threads.count() > 1 && !a.debugged()).then(crate::tokens::connect) {
            Some(Err(why)) => {
                let mut out = Out::new(format, color);
                out.emit(
                    &SourceMap::default(),
                    &Diagnostic::error(
                        "E0128",
                        format!(
                            "the token server in `{}` cannot be used",
                            crate::tokens::VAR
                        ),
                    )
                    .with_note(why)
                    .with_help(format!(
                        "a test runner sets `{}` for each simulation while its token server runs; \
                     unset it to run without one",
                        crate::tokens::VAR
                    )),
                );
                return out.finish(2);
            }
            Some(Ok(crate::tokens::Server::Pool(p))) => (Some(p), None),
            Some(Ok(crate::tokens::Server::Unreachable(why))) => (None, Some(why)),
            _ => (None, None),
        };
    if a.time_report {
        crate::timing::enable();
    }
    // Before elaboration: its constant evaluation reports warnings too.
    if a.ieee_warnings == Some(OnOffArg::Off) {
        yavs_interp::suppress_ieee_warnings(yavs_sem::default_stdlib().join("ieee"));
    }
    // Before elaboration: its constant evaluation collects with the same threshold.
    if let Some(b) = a.gc_threshold {
        yavs_interp::set_default_gc_threshold(b);
    }
    // A debugger reads and writes the variables of subprograms in their frame slots: keep them
    // there, before any function is optimised.
    if a.debugged() {
        yavs_interp::keep_variables();
    }
    // Eager Cranelift compiles the whole program before time 0 (no specialised copies, layout
    // slots); the layout slots also keep the 32-byte blocks the interpreter fuses in the frame, the
    // form compiled code is faster with (#756). `clift-auto` keeps only the blocks in the frame: its
    // code does not use the slots, which cost process-frame memory (user, 2026-10-26);
    // `YAVS_CLIFT_LAYOUT_SLOTS=1` adds them.
    match a.tier() {
        TierArg::Clift => yavs_interp::compiled_tier(),
        TierArg::CliftAuto if std::env::var("YAVS_CLIFT_LAYOUT_SLOTS").is_ok_and(|v| v == "1") => {
            yavs_interp::layout_slots()
        }
        TierArg::CliftAuto => yavs_interp::frame_blocks(),
        // (`auto` without Cranelift and the removed tiers stop before the run, `tier_of`.)
        TierArg::Interp | TierArg::Auto | TierArg::Llvm | TierArg::Auto3 => {}
    }
    // A plugin may deposit into process variables between activations, and the waveform
    // recorder reads them from their slots.
    if !a.vhpi.is_empty() || a.wave_vars() {
        yavs_interp::external_variables();
    }
    // Before any plugin or foreign library loads: their prints must not reach the protocol.
    if a.dap == Some(yavs_dap::Transport::Stdio) {
        match yavs_vhpi::divert_stdout() {
            Ok(f) => yavs_dap::set_stdout(f),
            Err(err) => {
                eprintln!("error: cannot protect standard output for `--dap=stdio`: {err}");
                return ExitCode::from(2);
            }
        }
    }
    let kind = |k| a.cov.is_some() && a.cov_kind.contains(&k);
    let Prepared {
        mut out,
        mut db,
        mut e,
        cfg,
        stop,
    } = match prepare(&a, format, color, encoding, tokens.is_some()) {
        Ok(p) => p,
        Err((out, code)) => {
            let status = out.finish(code);
            // Nobody but the client that started this process sees it (#934).
            if a.dap == Some(yavs_dap::Transport::Stdio) {
                yavs_dap::refuse(&out.error_text, code);
            }
            return status;
        }
    };
    let none = SourceMap::default();
    if let Some(why) = token_warning {
        out.emit(&none, &token_gone(why));
    }
    // Cycle mode: select and compile the region while the analysis is still there.
    let mut cycle_metas = None;
    let mut cycle_reporter: Option<yavs_cycle::Reporter> = None;
    if a.cycle_on() {
        let mode = match (a.cycle_strict.is_some(), a.cycle_report.is_some()) {
            (true, true) => yavs_cycle::Mode::StrictReport,
            (true, false) => yavs_cycle::Mode::Strict,
            (false, true) => yavs_cycle::Mode::Report,
            (false, false) => yavs_cycle::Mode::Run,
        };
        // The region's machine code is kept in the work library's compilation cache, as the
        // compiled tier's is; not with `--no-cache`.
        let work = a.common.work.split_once(':').map_or("", |(_, d)| d);
        yavs_cycle::set_cache(
            (!a.common.no_cache && !work.is_empty()).then(|| std::path::Path::new(work)),
        );
        // Its functions compile on `--threads` threads (those past the first on tokens under a
        // token server), no more than the CPUs the run may use.
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        yavs_cycle::set_threads(
            a.threads.count().min(cpus),
            tokens
                .clone()
                .map(|p| p as std::sync::Arc<dyn yavs_kernel::Tokens>),
        );
        // The region is two-state when its scope lies inside the `--two-state` scope (E2123 keeps
        // the two from overlapping in part).
        yavs_cycle::set_two_state(
            (e.procs.iter()).any(|p| e.cycle_in(p.scope) && e.two_in(p.scope)),
        );
        yavs_cycle::set_no_asserts(a.no_asserts);
        yavs_cycle::set_wave(
            a.wave
                .is_some()
                .then(|| yavs_wave::recorded_signals(&db, &e, wave_selection(&a))),
        );
        match yavs_cycle::plan(&db, &e, mode) {
            Ok(plan) => {
                if a.cycle_report.is_some() {
                    use std::io::Write as _;
                    let written = match &mut report_file {
                        Some(f) => f.write_all(plan.report.as_bytes()),
                        None => std::io::stderr().write_all(plan.report.as_bytes()),
                    };
                    if let Err(err) = written {
                        let mut d = Diagnostic::error(
                            yavs_cycle::codes::REPORT_FILE,
                            "cannot write the cycle report",
                        );
                        d = d.with_note(err.to_string());
                        out.emit(&SourceMap::default(), &d);
                        return out.finish(2);
                    }
                    return out.finish(0);
                }
                eprint!("{}", plan.summary);
                e.region = plan.region;
                a.wave_held = plan.wave_held;
                cycle_metas = Some(plan.metas);
                cycle_reporter = Some(plan.reporter);
            }
            Err(ds) => {
                for d in &ds {
                    out.emit(&db.sources, d);
                }
                return out.finish(2);
            }
        }
    }
    let cfg_profile = a
        .profile
        .is_some()
        .then(yavs_kernel::profile::Profile::install);
    // A debug session always counts, for the console's `activity`.
    let activity =
        (a.activity.is_some() || a.debugged()).then(yavs_kernel::profile::Activity::install);
    if a.debugged() {
        let (db, e) = (Arc::new(db), Arc::new(e));
        // One signal thread, for the simulation of the moment.
        let live: Arc<std::sync::Mutex<Option<yavs_kernel::Interrupt>>> = Arc::default();
        let mut hooked = false;
        let view: ViewSlot = Arc::default();
        let viewer = view.clone();
        let attach = |sim: &mut yavs_kernel::SimControl,
                      built: Option<&yavs_elab::Built>,
                      db: &Arc<yavs_sem::Db>,
                      e: &Arc<yavs_elab::Elaborated>| {
            let rec = observers(&a, db, e, sim, built, &mut out, &view)?;
            if let Some(ac) = &activity {
                sim.subscribe(ac.observer());
            }
            *live.lock().unwrap_or_else(|p| p.into_inner()) = Some(sim.interrupt());
            if rec.is_some() && a.dap.is_some() && !std::mem::replace(&mut hooked, true) {
                // Ctrl-C ends the run between cycles so the file is finished (rule 11).
                let mut hooks = yavs_wave::interrupt::Handlers::default();
                let live = live.clone();
                let stop = move || {
                    if let Some(i) = &*live.lock().unwrap_or_else(|p| p.into_inner()) {
                        i.stop();
                    }
                };
                let _ = ctrl_c_stops(&mut hooks, stop, Arc::default(), true);
                yavs_wave::interrupt::start(hooks).map_err(handler_error)?;
            }
            let viewer = view.lock().unwrap_or_else(|p| p.into_inner()).clone();
            let viewer = viewer.map(|v| v as Arc<dyn yavs_dap::Viewer>);
            let wave_file = rec.as_ref().map(|r| r.0.clone());
            let (finish, sync) = match rec {
                Some((path, rec)) => {
                    let r = rec.clone();
                    let finish: yavs_dap::Finish = Box::new(move |sim| {
                        rec.finish(sim).err().map(|err| wave_error(&path, err))
                    });
                    let sync: yavs_dap::Sync = Box::new(move |stop| match stop {
                        Some((now, signals)) => r.sync_at(now, signals),
                        None => r.sync(),
                    });
                    (Some(finish), Some(sync))
                }
                None => (None, None),
            };
            Ok(yavs_dap::Attached {
                finish,
                sync,
                viewer,
                wave_file,
                activity: activity.clone(),
            })
        };
        let report: yavs_dap::Report = Box::new(|stats, rt| {
            crate::counters::report(stats, rt);
            yavs_interp::census_dump(40);
        });
        let options = yavs_dap::Options {
            no_restart: (!a.vhpi.is_empty() || !a.common.load.is_empty()).then(|| {
                "restart cannot reset the state of a library loaded with `--vhpi` or `--load`: \
                 start the run again"
                    .to_string()
            }),
            interactive: (!a.vhpi.is_empty()).then_some(yavs_vhpi::interactive as fn(bool)),
            reload: Some(reloader(argv, format, color, encoding)),
            hook: std::env::var(yavs_dap::HOOK_VAR).ok(),
            source_map: a.source_map.clone(),
            layout: layout_path(&a),
            hang_report: a.hang_report,
            assert_summary: a.assert_summary,
            activity: a.activity.clone(),
        };
        let loaded = yavs_dap::Loaded {
            db: db.clone(),
            e: e.clone(),
            cfg,
            stop,
        };
        let r = match a.dap {
            Some(t) => yavs_dap::serve(loaded, t, options, attach, report),
            None => crate::console::serve(
                loaded,
                &a.do_commands,
                a.interactive,
                color,
                options,
                attach,
                report,
            ),
        };
        // The file is finished: Surfer shows the whole run; the status never depends on it.
        view_end(&viewer, format, color);
        return match r {
            Ok(code) => out.finish(code),
            Err(d) => {
                out.emit(&db.sources, &d);
                out.finish(2)
            }
        };
    }
    // Nothing below reads the design but its source map unless a plugin, the waveform
    // recorder or coverage does: free the analysis results before the runtime is built (#409).
    if a.vhpi.is_empty() && a.wave.is_none() && a.cov.is_none() {
        db.release_analysis();
    }
    // `vhpi_control(vhpiReset)` builds it again (#832).
    let cfg_again = (!a.vhpi.is_empty()).then(|| cfg.clone());
    let (mut sim, mut built) = match e.build_full_once(cfg) {
        Ok(s) => s,
        // Package and instance initialisation runs VHDL code: report it with its VHDL stack.
        Err(err) => {
            out.emit(&db.sources, &e.runtime_diagnostic(&err));
            return out.finish(if err.exit_status() == 101 { 3 } else { 2 });
        }
    };
    // Where the processes are, for the diagnostics of a stuck run; read before the model is freed.
    let procs = e.proc_table();
    for w in e.no_wait_warnings(&procs) {
        out.emit(&db.sources, &w);
    }
    // One of them made an error by `-Werror`: the simulation does not start (#840).
    if out.errors > 0 {
        return out.finish(2);
    }
    // Held to the end of the run: `end` or a drop ends tier-up.
    let mut tier_up = match use_tier(built.as_ref().map(|b| &*b.rt), &a) {
        Ok(g) => g,
        Err(d) => {
            let code = if d.code == "E0120" { 2 } else { 3 };
            out.emit(&none, &d);
            return out.finish(code);
        }
    };
    if cfg_profile.is_some()
        && a.tier() == TierArg::Interp
        && let Some(b) = &built
    {
        crate::profile::watch_interpreter(&b.rt);
    }
    // Only the design writes to standard output: no plugin, no foreign code.
    let foreign =
        e.ir.as_ref()
            .is_some_and(|ir| ir.program.foreign.iter().next().is_some());
    if a.vhpi.is_empty() && a.common.load.is_empty() && !foreign {
        crate::stdout::buffer();
    }
    if let Some(p) = &tokens {
        sim.set_tokens(p.clone());
    }
    // `--threads=auto` past the static estimate remembers what the last run of this command line
    // found (#884).
    let memory = sim
        .threads_verdict()
        .is_some_and(|v| v != yavs_kernel::AutoVerdict::Static)
        .then(|| {
            crate::threads::Memory::open(
                &a.common.work,
                a.common.no_cache,
                &run_id(&a.common.generics),
            )
        })
        .flatten();
    if let Some(m) = &memory {
        sim.set_threads_hint(m.hint);
    }
    sim.subscribe(Box::new(Printer));
    if let Some(ac) = &activity {
        sim.subscribe(ac.observer());
    }
    if a.assert_summary
        && let Some(b) = &built
    {
        b.rt.keep_assert_sites();
    }
    let activity_names = activity.as_ref().map(|_| yavs_elab::ActivityNames {
        procs: (0..sim.process_count())
            .map(|p| {
                sim.process_name(yavs_kernel::ProcId(p as u32))
                    .unwrap_or("?")
                    .to_string()
            })
            .collect(),
        signals: (0..sim.signal_count())
            .map(|s| {
                sim.signal_name(yavs_kernel::SignalId(s as u32))
                    .unwrap_or("?")
                    .to_string()
            })
            .collect(),
    });
    let on_pipe = sim.interrupt();
    crate::stdout::on_broken(move || on_pipe.stop());
    let mut rt = built.as_ref().map(|b| b.rt.clone());
    // The asserts of the cycle region's top-level members go through the normal mode's report
    // path: the assert counts (the exit status), enables and formats.
    if let (Some(slot), Some(rt)) = (&cycle_reporter, &rt) {
        let rt = rt.clone();
        let _ = slot.set(Arc::new(
            move |ctx: &yavs_kernel::Ctx<'_>, s: yavs_kernel::Severity, t: String| {
                rt.assert_report(ctx, s, t)
            },
        ));
    }
    // Toggle coverage watches the value-change bus; without it nothing is subscribed.
    let toggles = kind(CovKindArg::Toggle).then(|| {
        let (t, skipped) = yavs_cov::toggle::toggles(&db, &e, a.cov_toggle_max);
        for s in skipped {
            out.emit(
                &none,
                &Diagnostic::warning(
                    "W0115",
                    format!("`{}` is not in the toggle coverage", s.path),
                )
                .with_note(format!(
                    "it has {} scalars, more than `--cov-toggle-max={}`",
                    s.elems, a.cov_toggle_max
                )),
            );
        }
        sim.subscribe(Box::new(t.clone()));
        t
    });
    // State machine coverage the same way, over the machines detection finds.
    let mut unmeasured = std::collections::BTreeSet::new();
    let fsm = kind(CovKindArg::Fsm).then(|| {
        let reading = yavs_cov::fsm::Reading {
            translate_off: a.cov_exclude_translate_off,
            directives: a.common.coverage_directives == DirectivesArg::Apply,
        };
        let (f, missed, warns) = yavs_cov::fsm::fsm(&db, &e, reading);
        for d in &warns {
            out.emit(&db.sources, d);
        }
        for (span, text) in missed {
            let src = db.sources.get(span.file);
            unmeasured.insert((
                src.path.clone(),
                src.line_col(span.start).0 as u32,
                text.clone(),
            ));
            out.emit(
                &db.sources,
                &Diagnostic::warning("W0120", format!("not measured as a state machine: {text}"))
                    .with_primary(span, "this looks like a state machine")
                    .with_help("`yavs --explain W0120` says which forms are measured"),
            );
        }
        sim.subscribe(Box::new(f.clone()));
        f
    });
    let interrupted = Arc::new(AtomicBool::new(false));
    let view: ViewSlot = Arc::default();
    let recorder = match observers(&a, &db, &e, &mut sim, built.as_ref(), &mut out, &view) {
        Ok(r) => r,
        Err(d) => {
            out.emit(&none, &d);
            return out.finish(2);
        }
    };
    // One thread for Ctrl-C/SIGTERM, SIGUSR1 (hang report) and the output flusher (#562).
    // With a recorder the first signal ends the run between cycles so that the file is finished
    // (rule 11). With `--profile` it does so that the profile of the time so far is printed; the
    // exit status stays 130. Else, with output collected, it writes the reports that wait in
    // the buffer out and exits at once.
    let signalled = Arc::new(AtomicBool::new(false));
    // The simulation of the moment: a VHPI reset replaces it.
    let live = Arc::new(std::sync::Mutex::new(sim.interrupt()));
    let current = live.clone();
    let mut hooks = yavs_wave::interrupt::Handlers {
        usr1: Some(crate::stuck::on_request(move || {
            current.lock().unwrap_or_else(|p| p.into_inner()).pause()
        })),
        ..Default::default()
    };
    if crate::stdout::is_on() {
        hooks.tick = Some((crate::stdout::TICK, Box::new(crate::stdout::flush)));
    }
    let launch = tier_up.as_ref().map(|t| t.launcher(format, color));
    // After a VHPI reset the signal thread must not start the old simulation's tier-up.
    let tier_up_current = Arc::new(AtomicBool::new(true));
    let still = tier_up_current.clone();
    hooks.after = launch.clone().map(|(after, f)| {
        let start = move || {
            if still.load(Ordering::SeqCst) {
                f();
            }
        };
        (after, Box::new(start) as _)
    });
    let keep_exit = !a.common.load.is_empty() || !a.vhpi.is_empty();
    if recorder.is_some()
        || cfg_profile.is_some()
        || activity.is_some()
        || a.assert_summary
        || !a.vhpi.is_empty()
    {
        let flag = if recorder.is_some() {
            &interrupted
        } else {
            &signalled
        };
        let current = live.clone();
        let stop = move || {
            yavs_vhpi::note_interrupt();
            current.lock().unwrap_or_else(|p| p.into_inner()).stop();
        };
        let first = ctrl_c_stops(&mut hooks, stop, flag.clone(), keep_exit);
        *STDIN_STOP.lock().unwrap_or_else(|p| p.into_inner()) = Some(first);
    } else if crate::stdout::is_on() || tier_up.is_some() {
        // (With a compiled tier a signal ends the run here too, not by its default action: the
        // compilation cache's lists are stored first.)
        hooks.first = Some(Box::new(move || {
            crate::stdout::flush();
            exit_after_signal(130, keep_exit);
        }));
    }
    if let Err(err) = yavs_wave::interrupt::start(hooks) {
        if recorder.is_some() {
            out.emit(&none, &handler_error(err));
            return out.finish(2);
        }
        // No helper thread to start it later.
        if let Some((_, f)) = &launch {
            f();
        }
        crate::stdout::unbuffer();
        out.emit(
            &none,
            &Diagnostic::warning(
                "W0116",
                "cannot install the signal handlers (Ctrl-C, SIGUSR1 hang reports)",
            )
            .with_note(err.to_string()),
        );
    }
    let regions: Vec<String> = cfg_profile
        .iter()
        .flat_map(|_| &e.procs)
        .map(|p| {
            let region = e.hier.scope(p.scope).parent.unwrap_or(p.scope);
            e.hier.dotted_in(region, yavs_elab::Case::Lrm)
        })
        .collect();
    // Nothing below reads the elaborated model but its IR (run-time diagnostics) unless a
    // plugin, the waveform recorder or coverage does (#421).
    if a.vhpi.is_empty() && a.wave.is_none() && a.cov.is_none() {
        e.release_for_run();
    }
    crate::timing::mark("init");
    crate::counters::start();
    let sampler = cfg_profile.map(|p| {
        crate::profile::Sampler::start(
            p,
            rt.as_ref().map(|rt| rt.profile_sampler()),
            rt.as_ref().map(|rt| rt.line_sampler()),
            regions,
        )
    });
    let max = a.hang_report.unwrap_or(30);
    let r = loop {
        let r = sim.run_until(stop);
        if r.is_ok()
            && let Some(cfg) = &cfg_again
            && yavs_vhpi::reset_pending()
            && !signalled.load(Ordering::SeqCst)
        {
            // The old simulation goes first: its thread pool and open files.
            drop(sim);
            let (again, b) = match e.build_full(cfg.clone()) {
                Ok(s) => s,
                Err(err) => {
                    out.emit(&db.sources, &e.runtime_diagnostic(&err));
                    return out.finish(if err.exit_status() == 101 { 3 } else { 2 });
                }
            };
            sim = again;
            built = b;
            rt = built.as_ref().map(|b| b.rt.clone());
            tier_up_current.store(false, Ordering::SeqCst);
            tier_up = match use_tier(rt.as_deref(), &a) {
                Ok(g) => g,
                Err(d) => {
                    out.emit(&none, &d);
                    return out.finish(3);
                }
            };
            if let Some(t) = &tier_up {
                (t.launcher(format, color).1)();
            }
            if let Some(p) = &tokens {
                sim.set_tokens(p.clone());
            }
            sim.subscribe(Box::new(Printer));
            if let Err(d) = observers(&a, &db, &e, &mut sim, built.as_ref(), &mut out, &view) {
                out.emit(&none, &d);
                return out.finish(2);
            }
            *live.lock().unwrap_or_else(|p| p.into_inner()) = sim.interrupt();
            yavs_vhpi::reset_done();
            continue;
        }
        if matches!(r, Ok(RunStatus::Paused)) && crate::stuck::take_request() {
            let report = sim.stuck_report();
            let d = e.stuck_diagnostic(&report, yavs_elab::StuckWhy::Requested, &procs, max);
            out.emit(&db.sources, &with_seed(d, a.shuffle));
            continue;
        }
        if a.hang_report.is_some() {
            let why = match &r {
                Ok(RunStatus::Paused) => Some(yavs_elab::StuckWhy::StopTime(stop)),
                Ok(RunStatus::Ended(EndReason::Idle)) => Some(yavs_elab::StuckWhy::Idle),
                _ => None,
            };
            if let Some(why) = why {
                let report = sim.stuck_report();
                if why != yavs_elab::StuckWhy::Idle || crate::stuck::idle_is_stuck(&report) {
                    let d = e.stuck_diagnostic(&report, why, &procs, max);
                    out.emit(&db.sources, &with_seed(d, a.shuffle));
                }
            }
        }
        break r;
    };
    crate::timing::mark("simulate");
    crate::stdout::flush();
    let mut profile_error = None;
    if let (Some(s), Some(file)) = (sampler, &a.profile) {
        profile_error = s
            .finish(rt.as_deref(), &db.sources, file.as_deref())
            .err()
            .map(|err| (file.clone().unwrap_or_default(), err));
    }
    crate::timing::report();
    crate::counters::report(sim.stats(), rt.as_deref());
    yavs_interp::census_dump(40);
    if let Some(v) = sim.threads_verdict() {
        if a.verbose {
            eprintln!(
                "{}",
                crate::threads::note(v, memory.as_ref().and_then(|m| m.hint))
            );
        }
        if let Some(m) = &memory {
            m.save(Some(v));
        }
    }
    let mut activity_error = None;
    if let (Some(ac), Some(names), Some(file)) = (&activity, &activity_names, &a.activity) {
        let (runs, events) = (ac.runs(), ac.events());
        eprint!(
            "{}",
            yavs_elab::activity_text(&e, &procs, &runs, &events, names, &db.sources)
        );
        if let Some(path) = file {
            let j = yavs_elab::activity_json(&e, &procs, &runs, &events, names, &db.sources);
            activity_error = std::fs::write(path, format!("{j:#}\n"))
                .err()
                .map(|err| (path.clone(), err));
        }
    }
    if a.assert_summary {
        match format {
            MessageFormat::Json => eprintln!(
                "{}",
                yavs_elab::assert_summary_json(rt.as_deref(), &db.sources)
            ),
            _ => eprint!(
                "{}",
                yavs_elab::assert_summary_text(rt.as_deref(), &db.sources)
            ),
        }
    }
    if let Some(line) = cycle_metas.as_ref().and_then(|m| m.summary()) {
        eprint!("{line}");
    }
    if let Some((path, err)) = activity_error {
        out.emit(
            &none,
            &Diagnostic::error(
                "E0124",
                format!("cannot write the activity report `{path}`"),
            )
            .with_note(err.to_string()),
        );
        return out.finish(1);
    }
    if signalled.load(Ordering::SeqCst) {
        if let Some((path, err)) = profile_error {
            out.emit(
                &none,
                &Diagnostic::error("E0124", format!("cannot write the profile `{path}`"))
                    .with_note(err.to_string()),
            );
        }
        return out.finish(130);
    }
    let mut o = std::io::stdout().lock();
    let code = match r {
        Ok(RunStatus::Ended(EndReason::Stop(c) | EndReason::Finish(c))) => {
            let what = match r {
                Ok(RunStatus::Ended(EndReason::Stop(_))) => "STOP",
                _ => "FINISH",
            };
            let _ = writeln!(
                o,
                "** Note: {}fs+{}: {what} called with status {c}",
                sim.now().as_fs(),
                sim.delta()
            );
            if (0..=125).contains(&c) { c as u8 } else { 1 }
        }
        Ok(RunStatus::Ended(EndReason::Severity(_))) => 1,
        // Ctrl-C (status 130 like every other output mode: the file is finished below), or the
        // recorder stopped the run after a write error (reported below).
        Ok(RunStatus::Ended(EndReason::Requested)) => {
            if interrupted.load(Ordering::Relaxed) {
                let _ = writeln!(
                    o,
                    "** Note: {}fs+{}: simulation interrupted",
                    sim.now().as_fs(),
                    sim.delta()
                );
                130
            } else {
                1
            }
        }
        Ok(_) => 0,
        Err(err) => {
            let _ = o.flush();
            let d = e.runtime_diagnostic_in(&err, &procs);
            out.emit(&db.sources, &with_seed(d, a.shuffle));
            if err.exit_status() == 101 { 3 } else { 1 }
        }
    };
    let _ = o.flush();
    drop(o);
    let mut code = code;
    if let Some((path, err)) = profile_error {
        out.emit(
            &none,
            &Diagnostic::error("E0124", format!("cannot write the profile `{path}`"))
                .with_note(err.to_string()),
        );
        code = code.max(1);
    }
    if let Some((path, rec)) = recorder
        && let Err(err) = rec.finish(&sim)
    {
        out.emit(&none, &wave_error(&path, err));
        code = code.max(1);
    }
    // After the file is finished; the viewer never changes the status.
    view_end(&view, format, color);
    // A report of severity error or failure fails the run even below `--exit-severity`, unless
    // ClearVhdlAssert cleared the counts since: the status follows the VHDL assert counts of
    // std.env (test runners only look at zero or non-zero).
    // Reports made while elaborating (#349) count too.
    use yavs_kernel::Severity::{Error, Failure};
    // Given explicitly, the level is the whole threshold: a run that ends normally after
    // `error` reports below it exits 0 (the test runner passes `failure` and relies on it).
    let counted = if a.exit_severity.is_some() {
        &[Failure][..]
    } else {
        &[Error, Failure][..]
    };
    let failed = counted.iter().any(|&sv| {
        yavs_elab::elaboration_reports(sv) > 0
            || rt.as_ref().is_some_and(|rt| rt.assert_count(sv) > 0)
    });
    let mut code = if code == 0 && failed { 1 } else { code };
    // The coverage of the run so far, whatever its outcome.
    if let Some(path) = &a.cov {
        // A design without processes has no counters.
        let counts = rt.as_ref().map(|rt| rt.coverage()).unwrap_or_default();
        let (mut cov, warns) = yavs_cov::collect(&db, &e, &counts, a.cov_exclude_translate_off);
        for w in &warns {
            out.emit(&none, w);
        }
        cov.items.retain(|k, _| match k.kind {
            yavs_cov::Kind::Statement => kind(CovKindArg::Statement),
            yavs_cov::Kind::Branch(_) => kind(CovKindArg::Branch),
            yavs_cov::Kind::Toggle(_) | yavs_cov::Kind::Fsm(_) => false,
            yavs_cov::Kind::Condition(_) => kind(CovKindArg::Condition) || kind(CovKindArg::Assert),
            yavs_cov::Kind::Expression(_) => kind(CovKindArg::Expression),
            yavs_cov::Kind::Combination(_) => kind(CovKindArg::Combination),
        });
        if let Some(t) = &toggles {
            t.add_to(&mut cov);
        }
        if let Some(f) = &fsm {
            f.add_to(&mut cov);
        }
        cov.unmeasured = unmeasured;
        cov.attribute(
            &a.cov_test
                .clone()
                .unwrap_or_else(|| test_name(&a.common.top, &a.common.generics)),
        );
        if a.cov_embed_sources {
            cov.embed_sources(&db);
        }
        if let Err(err) = std::fs::write(path, cov.write()) {
            out.emit(
                &none,
                &Diagnostic::error("E0110", format!("cannot write coverage database `{path}`"))
                    .with_note(err.to_string()),
            );
            code = code.max(1);
        }
    }
    if tokens.is_some_and(|p| p.lost()) {
        out.emit(
            &none,
            &token_gone("the server closed the connection during the run".into()),
        );
    }
    let code = if out.errors > 0 { code.max(1) } else { code };
    let code = if crate::stdout::is_broken() {
        crate::stdout::BROKEN_STATUS
    } else {
        code
    };
    let done = out.finish(code);
    // The optimised copies of this run's functions go into the stored lowering of the design.
    e.learn();
    if let Some(rt) = &rt {
        e.learn_pre(rt);
    }
    if let Some(t) = tier_up {
        // `end` may end the process at once, without destructors: the files the design left
        // open are written out and closed first.
        if let Some(rt) = &rt {
            rt.close_files();
        }
        t.end(code, !a.common.load.is_empty() || !a.vhpi.is_empty());
    }
    // The process ends now: freeing the design and the runtime piece by piece only hands memory
    // back to an operating system that takes it anyway (a tenth of the run for a large design).
    // Runs with a waveform file or a plugin keep their orderly teardown. The files the design
    // left open are written out and closed first.
    if a.wave.is_none() && a.vhpi.is_empty() {
        if let Some(rt) = &rt {
            rt.close_files();
        }
        std::mem::forget((sim, built, rt, e, db));
    }
    done
}

/// The seed of a shuffled run, once at the start and again in a diagnostic that ends or
/// explains a run, so a failure found in a long log can be replayed.
fn shuffle_note(seed: u64) -> Diagnostic {
    Diagnostic::new(
        yavs_diag::Severity::Note,
        "",
        format!("process order is shuffled with seed {seed}; replay it with `--shuffle={seed}`"),
    )
}

/// What `--no-asserts` drops, at the start of the run: the assert and report statements of the
/// processes below the top-level unit (each process instance counts its own), as the lowering
/// drops them.
fn no_asserts_note(db: &Db, e: &yavs_elab::Elaborated) -> Diagnostic {
    use yavs_sem::hir::StmtKind;
    let (mut stmts, mut procs) = (0usize, 0usize);
    for p in &e.procs {
        let yavs_elab::ScopeKind::Instance { arch, .. } = e.hier.scope(e.instance_of(p.scope)).kind
        else {
            continue;
        };
        if arch == e.top.arch {
            continue;
        }
        let n = match &db.stmts[p.stmt].kind {
            StmtKind::ConcAssert { .. } => 1,
            StmtKind::Process { body, .. } => {
                let mut all = Vec::new();
                yavs_elab::reach::deep(db, body, &mut all);
                (all.iter())
                    .filter(|&&s| {
                        matches!(
                            db.stmts[s].kind,
                            StmtKind::Assert { .. } | StmtKind::Report { .. }
                        )
                    })
                    .count()
            }
            _ => 0,
        };
        stmts += n;
        procs += usize::from(n > 0);
    }
    let s = |n: usize| if n == 1 { "" } else { "s" };
    Diagnostic::new(
        yavs_diag::Severity::Note,
        "",
        format!(
            "`--no-asserts`: {stmts} assert and report statement{} in {procs} process{} below the \
             top-level unit are not evaluated",
            s(stmts),
            if procs == 1 { "" } else { "es" }
        ),
    )
}

/// What `--init-unset` and `--init-x` chose, at the start of the run: the seed of `random`, so
/// that the run can be repeated, and how many signal elements had no initial value.
fn init_notes(
    unset: Option<yavs_logic::start::Fill>,
    x: Option<yavs_logic::start::Fill>,
    elems: u64,
) -> Vec<Diagnostic> {
    let note = |t: String| Diagnostic::new(yavs_diag::Severity::Note, "", t);
    let mut v = Vec::new();
    if let Some(f) = unset {
        let s = if elems == 1 { "" } else { "s" };
        v.push(note(format!(
            "`--init-unset={}`: {elems} signal and port element{s} without an initial value start \
             at the chosen value, and so do the variables of processes; repeat the run with \
             `--init-unset={}`",
            f.text(),
            f.text()
        )));
    }
    if let Some(f) = x {
        v.push(note(format!(
            "`--init-x={}`: metavalue literals the design assigns take the chosen value; repeat \
             the run with `--init-x={}`",
            f.text(),
            f.text()
        )));
    }
    v
}

fn with_seed(d: Diagnostic, shuffle: Option<u64>) -> Diagnostic {
    match shuffle {
        Some(s) => d.with_note(format!(
            "process order was shuffled with seed {s}; replay it with `--shuffle={s}`"
        )),
        None => d,
    }
}

fn wave_error(path: &str, err: yavs_wave::Error) -> Diagnostic {
    Diagnostic::error("E0801", format!("cannot write the waveform file `{path}`"))
        .with_note(err.to_string())
}

/// Ends the process from the signal thread. (`keep_exit` chose an exit without handlers for the
/// removed LLVM tier, whose static destructors crashed under a busy compile thread, #625.)
fn exit_after_signal(code: u8, keep_exit: bool) -> ! {
    let _ = keep_exit;
    store_cache_lists();
    std::process::exit(code.into())
}

/// Store what the compile thread has noted for the compilation cache's lists, for an exit that
/// does not go through `StopTierUp::end` (a signal, standard input closing, a broken output). A
/// compile in flight does not hold it up; nothing new is no file operation.
pub(crate) fn store_cache_lists() {
    #[cfg(feature = "clift")]
    yavs_clift::flush_lists();
}

/// `--exit-on-stdin-close`: standard input goes to the null device for everything else (a plugin
/// or foreign library must not touch the pipe, see `yavs_vhpi::divert_stdin`) and a thread reads
/// the real one to its end, then ends the run as the first Ctrl-C does (status 130): with
/// a stop hook (a run that records a waveform, profiles, ...) between cycles so the files are
/// finished, else the process at once. Whatever arrives on the way is dropped.
// ponytail: a run that does not end within `STDIN_STOP_GRACE` of the request (stuck inside one
// cycle) is ended at once; the files are then readable up to their last flush.
fn exit_when_stdin_ends(keep_exit: bool) -> Result<(), std::io::Error> {
    let mut stdin = yavs_vhpi::divert_stdin()?;
    std::thread::Builder::new()
        .name("stdin-watch".into())
        .spawn(move || {
            let mut buf = [0u8; 256];
            loop {
                match stdin.read(&mut buf) {
                    Ok(n) if n > 0 => {}
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    _ => break,
                }
            }
            crate::stdout::flush();
            let _ = writeln!(
                std::io::stderr(),
                "yavs: standard input closed (the parent ended): stopping the run"
            );
            let stop = STDIN_STOP.lock().unwrap_or_else(|p| p.into_inner()).take();
            if let Some(stop) = stop {
                stop();
                std::thread::sleep(STDIN_STOP_GRACE);
            }
            exit_after_signal(130, keep_exit)
        })?;
    Ok(())
}

/// The first-Ctrl-C hook of the run, for the thread that watches standard input.
static STDIN_STOP: std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>> =
    std::sync::Mutex::new(None);
const STDIN_STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

/// The first Ctrl-C/SIGTERM sets `flag` and ends the run between cycles; the second writes out
/// the buffered output and exits. Returns the first-signal hook.
fn ctrl_c_stops(
    hooks: &mut yavs_wave::interrupt::Handlers,
    stop: impl Fn() + Send + Sync + 'static,
    flag: Arc<AtomicBool>,
    keep_exit: bool,
) -> Arc<dyn Fn() + Send + Sync> {
    let first: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        flag.store(true, Ordering::SeqCst);
        stop();
    });
    let f = first.clone();
    hooks.first = Some(Box::new(move || f()));
    hooks.at_exit = Some(Box::new(move || {
        crate::stdout::flush();
        exit_after_signal(1, keep_exit);
    }));
    first
}

fn handler_error(err: std::io::Error) -> Box<Diagnostic> {
    Box::new(
        Diagnostic::error("E0803", "cannot install the Ctrl-C handler").with_note(err.to_string()),
    )
}

/// Where the wave layout of this testbench is kept: in the work library, by the name of the top.
fn layout_path(a: &RunArgs) -> Option<std::path::PathBuf> {
    let dir = std::path::Path::new(a.common.work.split_once(':')?.1);
    let top = a.common.top.to_ascii_lowercase();
    Some(dir.join("yavs-wave-layout").join(format!("{top}.txt")))
}

/// The `--surfer` viewer of a run, made with its first recorder.
type ViewSlot = Arc<std::sync::Mutex<Option<Arc<crate::surfer::Surfer>>>>;

/// Show the whole run in the viewer. Lost contact is a warning that `-W error` does not promote
/// (user, 2026-10-30): the viewer never changes the status of a run.
fn view_end(view: &ViewSlot, format: MessageFormat, color: bool) {
    let v = view.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(w) = v.and_then(|v| v.end()) {
        crate::stdout::flush();
        eprint!(
            "{}",
            yavs_diag::render(&SourceMap::default(), &w, format, color)
        );
    }
}

/// What `--wave-include`, `--wave-exclude` and `--wave-max-array` select.
fn wave_selection(a: &RunArgs) -> yavs_wave::Selection {
    yavs_wave::Selection {
        include: (a.wave_include.iter())
            .map(|p| yavs_diag::dotted(p))
            .collect(),
        exclude: (a.wave_exclude.iter())
            .map(|p| yavs_diag::dotted(p))
            .collect(),
        max_array_elems: a.wave_max_array,
        held: Vec::new(),
    }
}

/// Subscribe the VHPI observer (`--vhpi`) and the waveform recorder (`--wave`) to `sim`, for
/// `yavs run` with or without `--dap`; returns the recorder and its file. `--surfer` starts the
/// viewer with the first recorder, and tells it of the next ones.
fn observers(
    a: &RunArgs,
    db: &yavs_sem::Db,
    e: &yavs_elab::Elaborated,
    sim: &mut yavs_kernel::SimControl,
    built: Option<&yavs_elab::Built>,
    out: &mut Out,
    view: &ViewSlot,
) -> Result<Option<(String, yavs_wave::Recorder)>, Box<Diagnostic>> {
    let none = SourceMap::default();
    if let Some(t) = Trace::from_env(e) {
        sim.subscribe(Box::new(t));
    }
    if !a.vhpi.is_empty() {
        if let Some(b) = built.cloned() {
            yavs_vhpi::set_runtime(b);
        }
        sim.subscribe(Box::new(yavs_vhpi::VhpiObserver));
    }
    let recorder = match &a.wave {
        None => None,
        Some(path) => {
            let sel = yavs_wave::Selection {
                held: a.wave_held.clone(),
                ..wave_selection(a)
            };
            let mut cfg = yavs_wave::WaveConfig::default();
            // `--surfer` flushes every second unless `--surfer-refresh` or the variable say
            // otherwise (#876).
            if a.surfer.is_some() {
                cfg.flush_interval = Some(std::time::Duration::from_secs(1));
            }
            // Default: no flush by the clock (reproducible bytes); a duration opts in (#666).
            match std::env::var("YAVS_WAVE_FLUSH").as_deref() {
                Err(_) => {}
                Ok("never") => cfg.flush_interval = None,
                Ok(v) => match parse_flush_interval(v) {
                    Some(d) => cfg.flush_interval = Some(d),
                    None => {
                        return Err(Box::new(
                            Diagnostic::error(
                                "E0801",
                                format!("cannot write the waveform file `{path}`"),
                            )
                            .with_note(format!(
                                "`YAVS_WAVE_FLUSH={v}`: use `never` or a duration such as `5s` or `500ms`"
                            )),
                        ));
                    }
                },
            }
            if a.surfer_refresh.is_some() {
                cfg.flush_interval = a.surfer_refresh;
            }
            let every = cfg.flush_interval;
            match yavs_wave::record(
                db,
                e,
                std::path::Path::new(path),
                sel,
                cfg,
                built.filter(|_| a.wave_vars()),
            ) {
                Ok((rec, hier)) => {
                    for p in &hier.held {
                        out.emit(
                            &none,
                            &Diagnostic::warning(
                                "W0802",
                                format!("`{p}` is not recorded in the waveform"),
                            )
                            .with_note(
                                "cycle mode keeps this memory of integers or enumerations in its \
                                 region and cannot export its values",
                            )
                            .with_help("run without `--cycle` to record it"),
                        );
                    }
                    for s in &hier.skipped {
                        let why = match s.elems {
                            Some(n) => format!(
                                "it has {n} elements, more than `--wave-max-array={}`",
                                a.wave_max_array
                            ),
                            None => "its bounds are known only when the simulation runs".into(),
                        };
                        out.emit(
                            &none,
                            &Diagnostic::warning(
                                "W0802",
                                format!("`{}` is not recorded in the waveform", s.path),
                            )
                            .with_note(why),
                        );
                    }
                    sim.subscribe(Box::new(rec.clone()));
                    if let Some(addr) = &a.surfer {
                        // The file holds its hierarchy once a block is written.
                        rec.sync();
                        let mut slot = view.lock().unwrap_or_else(|p| p.into_inner());
                        match &*slot {
                            Some(v) => v.restart(),
                            None => {
                                if a.wave_default {
                                    let note = format!("the waveform is written to `{path}`");
                                    out.emit(
                                        &none,
                                        &Diagnostic::new(yavs_diag::Severity::Note, "", note),
                                    );
                                }
                                let all = !a.wave_include.is_empty();
                                let (mut names, over) = crate::surfer::names(&hier, all);
                                let recorded = crate::surfer::recorded(&hier);
                                // The list of the last session of this testbench, what still exists.
                                if let Some(saved) = layout_path(a).and_then(|f| {
                                    yavs_dap::load_layout(&f, &|i| {
                                        recorded.contains_key(&i.to_ascii_lowercase())
                                    })
                                    .ok()
                                }) {
                                    names = saved.0;
                                }
                                if over > 0 {
                                    let note = format!(
                                        "{over} more signals are recorded but not shown: `wave add` or Surfer's own commands add them"
                                    );
                                    out.emit(
                                        &none,
                                        &Diagnostic::new(yavs_diag::Severity::Note, "", note),
                                    );
                                }
                                *slot = Some(crate::surfer::Surfer::start(
                                    addr.as_deref(),
                                    std::path::Path::new(path),
                                    names,
                                    recorded,
                                    every,
                                    layout_path(a),
                                )?);
                            }
                        }
                    }
                    Some((path.clone(), rec))
                }
                Err(err) => return Err(Box::new(wave_error(path, err))),
            }
        }
    };
    Ok(recorder)
}

/// Prints reports and `OUTPUT` text on stdout in the documented format (cli-contract section 5;
/// tools/difftest parses it).
/// Developers (`YAVS_TRACE=FILE` with `YAVS_TRACE_SIGNALS=LIST`, one leaf name a line, as
/// `YAVS_CYCLE_SEEDS` writes them): at the end of each time step, every listed signal whose
/// value changed since the last line, as `time name value`; tools/difftest/seeddiff.py
/// compares the trace of the normal mode with that of `--cycle`.
struct Trace {
    sigs: Vec<(yavs_kernel::SigRef, String, String)>,
    out: std::io::BufWriter<std::fs::File>,
}

impl Trace {
    fn from_env(e: &yavs_elab::Elaborated) -> Option<Trace> {
        let path = std::env::var_os("YAVS_TRACE")?;
        let list = std::env::var_os("YAVS_TRACE_SIGNALS")?;
        let names = std::fs::read_to_string(&list)
            .map_err(|x| eprintln!("YAVS_TRACE_SIGNALS: {}: {x}", list.to_string_lossy()))
            .ok()?;
        let want: std::collections::HashSet<&str> = names.lines().collect();
        let sigs: Vec<_> = (0..e.nets.leaves.len() as u32)
            .map(|l| (l, e.leaf_name(yavs_elab::LeafId(l))))
            .filter(|(_, n)| want.contains(n.as_str()))
            .map(|(l, n)| {
                let l = yavs_elab::LeafId(l);
                let r = yavs_kernel::Range::new(0, e.nets.leaf(l).ty.len);
                (e.nets.kref(l, r), n, String::new())
            })
            .collect();
        let found: std::collections::HashSet<&str> = sigs.iter().map(|s| s.1.as_str()).collect();
        if let Some(miss) = want.iter().find(|n| !found.contains(**n)) {
            eprintln!(
                "YAVS_TRACE: {} of {} signals not in this design, such as `{miss}`",
                want.len() - found.len(),
                want.len()
            );
        }
        let f = std::fs::File::create(&path)
            .map_err(|x| eprintln!("YAVS_TRACE: {}: {x}", path.to_string_lossy()))
            .ok()?;
        Some(Trace {
            sigs,
            out: std::io::BufWriter::new(f),
        })
    }
}

impl yavs_kernel::Observer for Trace {
    fn wants_phase(&self, p: yavs_kernel::Phase) -> bool {
        matches!(
            p,
            yavs_kernel::Phase::EndOfTimeStep | yavs_kernel::Phase::EndOfSim
        )
    }

    fn wants_value_changes(&self) -> bool {
        false
    }

    fn phase(&mut self, hook: &mut yavs_kernel::Hook<'_>, p: yavs_kernel::Phase) {
        use std::io::Write;
        if p == yavs_kernel::Phase::EndOfSim {
            let _ = writeln!(self.out, "{} - end", hook.now().as_fs());
            let _ = self.out.flush();
            return;
        }
        let t = hook.now().as_fs();
        let mut wrote = false;
        for (s, name, last) in &mut self.sigs {
            let Ok(v) = hook.value(*s) else { continue };
            let v = v.to_string();
            if *last != v {
                let _ = writeln!(self.out, "{t} {name} {v}");
                *last = v;
                wrote = true;
            }
        }
        // A run that ends at its stop time exits without dropping the observer.
        if wrote {
            let _ = self.out.flush();
        }
    }
}

struct Printer;

impl yavs_kernel::Observer for Printer {
    fn wants_phase(&self, _: yavs_kernel::Phase) -> bool {
        false
    }

    fn wants_value_changes(&self) -> bool {
        false
    }

    fn report(&mut self, hook: &mut yavs_kernel::Hook<'_>, r: &yavs_kernel::Report) {
        let (kind, name) = match (r.process, &r.context) {
            (Some(p), _) => ("Process", hook.process_name(p).unwrap_or("?")),
            (None, c) => ("Function", c.as_deref().unwrap_or("?")),
        };
        print_report(hook.now(), hook.delta(), r.severity, &r.message, kind, name);
    }

    fn output(&mut self, _: &mut yavs_kernel::Hook<'_>, _: yavs_kernel::ProcId, bytes: &[u8]) {
        crate::stdout::write(bytes);
    }

    // Processes that run serially write their reports as they make them (#483).
    fn live_sink(&self) -> Option<Arc<dyn yavs_kernel::LiveSink>> {
        Some(Arc::new(Printer))
    }
}

impl yavs_kernel::LiveSink for Printer {
    fn report(
        &self,
        now: yavs_kernel::Time,
        delta: u32,
        process: &str,
        severity: yavs_kernel::Severity,
        message: &str,
    ) {
        print_report(now, delta, severity, message, "Process", process);
    }

    fn output(&self, bytes: &[u8]) {
        crate::stdout::write(bytes);
    }
}

fn print_report(
    now: yavs_kernel::Time,
    delta: u32,
    severity: yavs_kernel::Severity,
    message: &str,
    kind: &str,
    name: &str,
) {
    let sev = match severity {
        yavs_kernel::Severity::Note => "Note",
        yavs_kernel::Severity::Warning => "Warning",
        yavs_kernel::Severity::Error => "Error",
        yavs_kernel::Severity::Failure => "Failure",
    };
    // Formatted straight into the output buffer: a run with many warnings spent more on the
    // intermediate strings than on the text.
    crate::stdout::write_with(|b| {
        let _ = writeln!(
            b,
            "** {sev}: {}fs+{delta}: {message}\n    {kind} {name}",
            now.as_fs()
        );
    });
}

/// The default `--cov-test`: the enabled test cases of a `runner_cfg` generic (its
/// `enabled_test_cases : NAME` field; `,,` is a comma), else `top(g1=v1,g2=v2)` with the
/// `-g` generics in command-line order.
fn test_name(top: &str, generics: &[(String, String)]) -> String {
    let cfg = generics
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("runner_cfg"))
        .and_then(|(_, v)| {
            cfg_fields(v)
                .into_iter()
                .find(|(k, _)| k == "enabled_test_cases")
        })
        .map(|(_, t)| t)
        .filter(|t| !t.is_empty());
    if let Some(t) = cfg {
        return t;
    }
    if generics.is_empty() {
        return top.to_string();
    }
    let g: Vec<String> = generics.iter().map(|(n, v)| format!("{n}={v}")).collect();
    format!("{top}({})", g.join(","))
}

/// The `key : value` fields of a `runner_cfg` value, trimmed (the test runner's encoding: a
/// doubled `,` or `:` is the character itself).
fn cfg_fields(v: &str) -> Vec<(String, String)> {
    let v = v
        .trim_matches('"')
        .replace(",,", "\0")
        .replace("::", "\u{1}");
    let back = |s: &str| s.trim().replace('\0', ",").replace('\u{1}', ":");
    v.split(',')
        .filter_map(|f| f.split_once(':'))
        .map(|(k, x)| (back(k), back(x)))
        .collect()
}

#[test]
fn default_test_names() {
    let g = |v: &[(&str, &str)]| -> Vec<(String, String)> {
        v.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    };
    assert_eq!(test_name("tb", &[]), "tb");
    assert_eq!(
        test_name("tb", &g(&[("n", "0"), ("w", "8")])),
        "tb(n=0,w=8)"
    );
    let cfg = "\"enabled_test_cases : lib.tb.a,,b,output path : x,\"";
    assert_eq!(test_name("tb", &g(&[("runner_cfg", cfg)])), "lib.tb.a,b");
    let cfg = "enabled_test_cases : lib.tb.a::b,seed : 1";
    assert_eq!(test_name("tb", &g(&[("runner_cfg", cfg)])), "lib.tb.a:b");
}

/// `10ms`, `1.5 ns`: a TIME literal.
/// The help line for the unit of a time `t` that names none: `10nss` has a unit like `ns`.
fn time_unit_help(t: &str) -> Option<String> {
    let t = t.trim_end();
    let unit = t.trim_start_matches(|c: char| !c.is_ascii_alphabetic());
    let units = ["fs", "ps", "ns", "us", "ms", "sec", "min", "hr"];
    let cands = units.into_iter().map(|u| (u, u));
    yavs_diag::suggest::suggest(&unit.to_ascii_lowercase(), "time unit", cands)
}

fn parse_time(t: &str) -> Result<yavs_kernel::Time, String> {
    let fs = yavs_std::value::time_literal(t).map_err(|e| e.to_string())?;
    yavs_kernel::Time::from_vhdl(fs).map_err(|e| e.to_string())
}

#[test]
fn gc_threshold_sizes() {
    assert_eq!(parse_size("4096"), Ok(4096));
    assert_eq!(parse_size("64k"), Ok(64 << 10));
    assert_eq!(parse_size("16M"), Ok(16 << 20));
    assert_eq!(parse_size("1g"), Ok(1 << 30));
    for bad in [
        "0",
        "0m",
        "",
        "m",
        "-1",
        "1.5m",
        "4x",
        "99999999999g",
        "1 m",
    ] {
        assert!(parse_size(bad).is_err(), "{bad}");
    }
}
