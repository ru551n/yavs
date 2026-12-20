#!/usr/bin/env python3
"""Differential test harness for yavs: run corpus testbenches on a candidate
simulator and diff the normalised output against checked-in reference
outputs of the first reference simulator (sim1) (`.expected`). Stdlib only. See README.md."""
import atexit, gzip, shutil, signal, argparse, zlib, concurrent.futures as cf, difflib, os, re, shlex, subprocess, sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import simconf  # noqa: E402

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
CORPUS = ROOT / "tests" / "corpus"
# Work directory: unique per process unless DIFFTEST_CACHE is set, so parallel runs never collide.
CACHE = Path(os.environ.get("DIFFTEST_CACHE") or Path.home() / ".cache" / "yavs-difftest" / f"run-{os.getpid()}")
# the shared std/ieee store (#564) is private to this tool, never the user's
os.environ["YAVS_STD_CACHE"] = str(CACHE / "std")
MAX_JOBS = 8


def drop(path):
    """Remove the scratch directory of a passing case; failing cases stay for debugging."""
    shutil.rmtree(path, ignore_errors=True)


def cleanup(cache):
    """Remove the run's scratch directory except failing cases (kept, path printed)."""
    shutil.rmtree(cache / "std", ignore_errors=True)
    for d, _, _ in os.walk(cache, topdown=False):  # empty directories only
        try:
            os.rmdir(d)
        except OSError:
            pass
    if cache.exists():
        print(f"failing cases kept for debugging in {cache}", file=sys.stderr)


def guard(cache):
    """Clean up on exit and on SIGTERM (SIGINT raises KeyboardInterrupt, which also exits)."""
    atexit.register(cleanup, cache)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
TIMEOUT = 300
GZ_MIN = 1 << 20  # outputs larger than this are stored as .expected.gz
RC_ANALYSE, RC_ELAB = 97, 98
BLESS_REF = "sim1"  # the label whose output the checked-in .expected files hold

# Candidate command templates (run with bash -c). Placeholders: {file} {top}
# {std} {std2} {stop} {stop_flag} {res_flag} {relaxed} {work} {threads} {shuffle}.
# {psl} is `--psl` for the yavs template (header `psl`). {relaxed} is the candidate's own switch for the `relaxed` header (empty without it).
# Analysis output is shown only when analysis fails: its warnings (those of `relaxed` tests)
# are not simulation output.
# The reference templates (labels sim1, sim2, ...) are not tracked: key `difftest` of the label's section in
# tools/sims.local.conf (see tools/simconf.py), with the same placeholders and the 97/98 exit-code convention.
# analyze fails -> 97; `yavs elab` fails (usage, elaboration, "not implemented") -> 98. `yavs run`
# then passes its status through: `stop(2)` exits 2, the same code as an elaboration error.
# --shuffle is a plain switch in yavs, so {shuffle_on} replaces the seeded {shuffle_flag}.
YAVS = ('R=${{YAVS_BIN:-yavs}}; o=$("$R" analyze --std={std} --work=work:{work} {relaxed} {psl} {file} 2>&1) || {{ printf \'%s\\n\' "$o" >&2; exit 97; }}; '
        '"$R" elab --std={std} --work=work:{work} {relaxed} {psl} {top} || exit 98; '
        '"$R" run --std={std} --work=work:{work} {relaxed} {psl} {stop_flag} {res_flag} --threads={threads} {shuffle_on} $YAVS_RUN_FLAGS {top}')
# yavs with the interpreter alone (`--tier=interp`): the default tier is `auto` in a build with the `clift` feature.
YAVS_INTERP = YAVS.replace("--threads=", "--tier=interp --threads=")
# yavs compiling hot functions (`--tier=auto`): compared with the same `.expected`, so it must match the
# interpreter (rule 5) whenever compilation finishes.
YAVS_AUTO = YAVS.replace("--threads=", "--tier=auto --threads=")
# `--tier=auto` after a dropped first pass of two runs (in its own directory: file_append, #806), comparing an
# `elab` and a `run`: `.expected` holds both stages (#1030). The run links by pre-keys of the compilation cache what
# the first run of the closure compiled, before any run stored the program (with YAVS_CLIFT_PREKEY_CHECK set it
# generates the code anyway and checks it, #785). The first pass's work counters stay on stderr (`reach.py`).
_ELAB = YAVS_AUTO.index('"$R" elab')
_RUN = YAVS_AUTO.index('"$R" run')
YAVS_AUTO_WARM = (YAVS_AUTO[:_ELAB] + "mkdir w1; (cd w1 && " + YAVS_AUTO[_RUN:] + "; " + YAVS_AUTO[_RUN:]
                  + ") 2>&1 >/dev/null | grep '^counters: ' >&2; " + YAVS_AUTO[_ELAB:])
# yavs with the Cranelift tier (needs a yavs built with `--features clift`): every function
# compiled before time 0, and hot functions compiled in the background.
YAVS_CLIFT = YAVS.replace("--threads=", "--tier=clift --threads=")
YAVS_CLIFT_AUTO = YAVS.replace("--threads=", "--tier=clift-auto --threads=")
# Cranelift with a copy of every process that can have one from its third activation, every skip of
# a drive in generated code held against the kernel's full test: what `gate_checked` counts. The
# other templates reach that compare on hardly any test of the corpus, whose runs are short. Every wake
# done when a value is finished is checked against a scan of the signal's waiters (`YAVS_WAKE_CHECK`),
# every table lookup of a kernel program against its operators (`YAVS_PROG_TABLE`), every layout word computed in
# the code against the layout memo (`YAVS_CLIFT_LAYOUT_CHECK`).
YAVS_CLIFT_CHECK = "export YAVS_SPEC_ALL=1 YAVS_SPEC_AFTER=2 YAVS_INLCMP=check YAVS_IMAGE_AFTER=1 YAVS_IMAGE_CHECK=1 YAVS_CLIFT_HOLD_CHECK=1 YAVS_CLIFT_LAYOUT_CHECK=1 YAVS_WAKE_CHECK=1 YAVS_PROG_TABLE=check; " + YAVS.replace("--threads=", "--tier=clift-auto --tier-heat=1,0,0 --threads=")
# The count rule of `--tier=auto` at its tightest: every function asked for at its first call, a copy of
# every process that can have one from its second activation, the run waiting for what it asks
# (`YAVS_AUTO_SYNC`), so the rule's paths run on every test however short.
YAVS_CLIFT_COUNT1 = "export YAVS_AUTO_COUNT=1 YAVS_AUTO_GATE=0 YAVS_AUTO_SYNC=1 YAVS_SPEC_ALL=1; " + YAVS_CLIFT_AUTO
# Every block of compiled code lowered as if it never ran (`YAVS_CLIFT_CHEAP=all`: frame-mode code hands each
# block to the interpreter, a native frame leaves at each block after its first), and every second block (`alt`), so
# cheap and full blocks meet: correctness must not rest on a coverage list.
YAVS_CLIFT_CHEAP = "export YAVS_CLIFT_CHEAP=all; " + YAVS_CLIFT
YAVS_CLIFT_CHEAPALT = "export YAVS_CLIFT_CHEAP=alt; " + YAVS_CLIFT
TEMPLATES = {"yavs-clift-cheap": YAVS_CLIFT_CHEAP, "yavs-clift-cheapalt": YAVS_CLIFT_CHEAPALT, "yavs-clift-count1": YAVS_CLIFT_COUNT1, "yavs-clift-check": YAVS_CLIFT_CHECK, "yavs": YAVS, "yavs-interp": YAVS_INTERP, "yavs-auto": YAVS_AUTO, "yavs-auto-warm": YAVS_AUTO_WARM, "yavs-clift": YAVS_CLIFT, "yavs-clift-auto": YAVS_CLIFT_AUTO}
# yavs repeats analysis warnings when it loads the units: W1904 (a shared variable of a
# non-protected type) and W1302 (a 1993 homograph pair) are the warnings `relaxed` tests are about.
_RX = "--relaxed -Wno-W1904 -Wno-W1325 -Wno-W1501 -Wno-W1302"
RELAXED = {k: _RX for k in TEMPLATES}
# Fields masked by default per builtin candidate (a reference label: key `difftest_ignore`; the reference prints them all).
DEFAULT_IGNORE = {k: "" for k in TEMPLATES}

UNITS = {"fs": 1, "ps": 10**3, "ns": 10**6, "us": 10**9, "ms": 10**12, "sec": 10**15, "s": 10**15}


def to_fs(num, unit):
    return str(int(num) * UNITS[unit])


def esc(s):
    return s.replace("\\", "\\\\").replace("\n", "\\n").replace("\t", "\\t")


# ---------------------------------------------------------------- headers
HDR = re.compile(r"^--\s*difftest:\s*(.*)$")


def parse_header(path):
    h = {"top": None, "std": "2008", "stop": "", "exit": 0, "ref": "sim1", "ignore": "", "res": "",
         "relaxed": None, "psl": None, "spin": ""}
    for line in path.read_text().splitlines()[:15]:
        m = HDR.match(line)
        if m:
            for kv in m.group(1).split():
                k, _, v = kv.partition("=")
                if k not in h:
                    raise SystemExit(f"{path}: unknown header key {k!r}")
                h[k] = int(v) if k == "exit" else v
                if k in ("relaxed", "psl") and v:
                    raise SystemExit(f"{path}: header key {k!r} takes no value")
    if not h["top"]:
        raise SystemExit(f"{path}: missing '-- difftest: top=NAME' header")
    return h


# ---------------------------------------------------------------- running
def run(template, vhd, hdr, work, threads, shuffle, sandbox=True, fresh=True):
    """fresh=False keeps what `work` holds (the library and its compilation cache)."""
    if fresh:
        shutil.rmtree(work, ignore_errors=True)
    work.mkdir(parents=True, exist_ok=True)
    std = hdr["std"]
    script = template.format(
        file=shlex.quote(str(vhd)), top=hdr["top"], std=std,
        std2={"1993": "93", "2002": "02", "2008": "08", "2019": "19"}[std],
        stop=hdr["stop"], stop_flag=f"--stop-time={hdr['stop']}" if hdr["stop"] else "",
        res_flag=f"--resolution={hdr['res']}" if hdr["res"] else "", relaxed=hdr.get("relaxed_flag", ""),
        psl="--psl" if hdr["psl"] is not None else "",
        work=shlex.quote(str(work / "lib")), threads=threads, shuffle=shuffle or "",
        shuffle_flag=f"--shuffle={shuffle}" if shuffle else "",
        shuffle_on="--shuffle" if shuffle else "")
    if hdr["spin"]:  # the references do not read it
        script = f"export YAVS_SPIN_LIMIT={int(hdr['spin'])}; {script}"
    # By full path: on Windows a bare name finds System32's `timeout` and `bash` before those on PATH.
    cmd = [shutil.which("timeout"), str(TIMEOUT)]
    if sandbox:
        cmd += ["systemd-run", "--user", "--scope", "-q", "-p", "MemoryMax=2G"]
    cmd += [shutil.which("bash"), "-c", script]
    p = subprocess.run(cmd, capture_output=True, text=True, errors="replace", cwd=work)
    (work / "stdout.txt").write_text(p.stdout)
    (work / "stderr.txt").write_text(p.stderr)
    return p.returncode, p.stdout, p.stderr


# ---------------------------------------------------------------- normalise
FMT1_HDR = re.compile(r"^\*\* (Note|Warning|Error|Failure|Fatal): (\d+)([a-z]+)\+(\d+): (.*)$")
FMT1_TRACE = re.compile(r"^\s+(Process|Procedure|Function|Protected|Instance|Package|Port conversion)\b\s*(\S*)")
# Source snippets, the "Label L at file:line" line of a PSL directive with a report, and the
# "Type T at file:line" line of a record length error.
FMT1_SNIP = re.compile(r"^\s*(>|\||\d+ \||(Label|Type) \S+ at \S+:\d+$)")
FMT1_CTL = re.compile(r"^(FINISH|STOP) called(?: with status (\d+))?$")
FMT2_HDR = re.compile(r"^\S+?:\d+:\d+:@(\d+)([a-z]+):\((?:psl )?(?:report|assertion|assumption|cover) (\w+)\): (.*)$")
FMT2_CTL = re.compile(r"^simulation (finished|stopped) @(\d+)([a-z]+)(?: with status (\d+))?$")
FMT2_ERR = re.compile(r"^\w+:error: (.*)$")
FMT2_INFO = re.compile(r"^\w+:info: ")
YAVS_RTE = re.compile(r"^error\[(?:E3\d{3}|E9999)\]: (.*)$")
YAVS_AT = re.compile(r"^\s*= note: at (\d+) ([a-z]+), delta (\d+)(?:, in process (.+))?")


YAVS_LOC = re.compile(r"^\s*--> (?:.*/)?([^/]+:\d+:\d+)$")


def code_loc(err):
    """Each failed check (E3009) of `err` as its code and source place (file name, line, column)
    only: cycle mode's default contract leaves the operands' values out of the message (A34)."""
    lines = err.splitlines()
    for i, l in enumerate(lines):
        if l.startswith("error[E3009]: "):
            at = next((m.group(1) for m in map(YAVS_LOC.match, lines[i + 1:i + 3]) if m), "?")
            lines[i] = f"error[E3009]: E3009 at {at}"
    return "\n".join(lines)


def yavs_fatal(out, err):
    """yavs prints a runtime error as a rustc-style diagnostic on stderr (code E3xxx or E9999,
    a `= note: at T, delta D` line): turn it into sim1's `** Fatal` line at the end of stdout,
    where its other output is, and drop the block and the "aborting" summary."""
    lines, keep, fatal = err.splitlines(), [], []
    i = 0
    while i < len(lines):
        m = YAVS_RTE.match(lines[i])
        j = i + 1
        while m and j < len(lines) and not lines[j].startswith("error"):
            j += 1
        at = [YAVS_AT.match(l) for l in lines[i:j]] if m else []
        at = next((a for a in at if a), None)
        if at:
            fatal.append(f"** Fatal: {at.group(1)}{at.group(2)}+{at.group(3)}: {m.group(1)}")
            # sim1's trace names the process only when the error is inside a subprogram, which
            # yavs shows as a "called from here" label (#506).
            if at.group(4) and any("called from here" in l for l in lines[i:j]):
                fatal.append(f"   Process {at.group(4)}")
            i = j
            continue
        if not (fatal and lines[i].startswith("error: aborting due to")):
            keep.append(lines[i])
        i += 1
    return "\n".join(out.splitlines() + fatal), "\n".join(keep)


# A process without a label: yavs says what it is and where (`tb.clk <= ... (tb.vhd:17)`), sim1
# gives it a number. Neither is a name to compare.
YAVS_UNLABELLED = re.compile(r"\(\S+:\d+(:\d+)?\)\s*$")
SIM1_UNLABELLED = re.compile(r":_p\d+$")


def process_path(line, trace, yavs, names=False):
    """`names` (both runs yavs): an unlabelled process by its path and place, not `-`."""
    if yavs:
        m = YAVS_UNLABELLED.search(line)
        if m and names:
            return lrm_path(trace.group(2)) + " " + m.group(0).strip()
        return "-" if m else lrm_path(trace.group(2))
    return trace.group(2)


def lrm_path(p):
    """A dotted yavs process path in the reference simulators' form: `tb.g(1).p` is `:tb:g(1):p`.
    Dots in an extended identifier or a generate index stay, so the comparison stays exact."""
    out, ext, depth, quoted = [":"], False, 0, 0
    for c in p:
        sep = False
        if quoted:
            quoted -= 1
        elif ext:
            ext = c != "\\"
        elif c == "\\":
            ext = True
        elif c in "()":
            depth += 1 if c == "(" else -1
        elif c == "'" and depth:
            quoted = 2
        else:
            sep = c == "." and not depth
        out.append(":" if sep else c)
    return "".join(out)


def norm_msg(m):
    return "Assertion violation" if m == "Assertion violation." else m  # sim1 adds a full stop


def normalise(rc, out, err, yavs=False, names=False):
    """Return canonical lines: exit, diag events, stdout lines.
    Event line: diag TAB sev TAB time_fs TAB delta TAB path TAB msg ('-' = absent)."""
    diags, outl = [], []
    cur = None
    if yavs:
        out, err = yavs_fatal(out, err)
    swallow = False

    def flush():
        nonlocal cur
        if cur:
            if cur[4] == "Assertion violation":
                cur[3] = "-"  # sim1 prints a source snippet, not the process, for the default message
            cur[4] = esc(cur[4])
            diags.append("\t".join(["diag"] + cur))
        cur = None

    def ctl(kind, status, t, d):
        diags.append("\t".join(["diag", kind.lower(), t, d, "-", status]))

    for stream, text in (("out", out), ("err", err)):  # sim2: reports on stdout, errors on stderr
        for line in text.splitlines():
            if yavs and line.startswith("note: process order is shuffled with seed"):
                continue  # `--shuffle` announces its seed on stderr
            if yavs and stream == "err" and line.startswith(("design under test: ", "two-state: ")):
                continue  # the scope `--cycle` and `--two-state` found
            if swallow and stream == "err" and (FMT1_TRACE.match(line) or FMT1_SNIP.match(line)):
                continue
            swallow = False
            m = FMT1_HDR.match(line)
            if m:
                flush()
                sev, n, u, d, msg = m.groups()
                t = to_fs(n, u)
                c = FMT1_CTL.match(msg)
                if c:
                    ctl(c.group(1), c.group(2) or "0", t, d)
                    swallow = True
                    continue
                cur = [sev.lower(), t, d, "-", norm_msg(msg)]
                continue
            m = FMT2_HDR.match(line)
            if m:
                flush()
                n, u, sev, msg = m.groups()
                cur = [sev, to_fs(n, u), "-", "-", norm_msg(msg)]
                continue
            m = FMT2_CTL.match(line)
            if m:
                flush()
                ctl({"finished": "finish", "stopped": "stop"}[m.group(1)], m.group(4) or "0",
                    to_fs(m.group(2), m.group(3)), "-")
                continue
            if FMT2_INFO.match(line):
                continue  # e.g. "simulation stopped by --stop-time"
            m = FMT2_ERR.match(line)
            if m:
                flush()
                if m.group(1) not in ("assertion failed", "simulation failed"):
                    diags.append("\t".join(["diag", "fatal", "-", "-", "-", esc(m.group(1))]))
                continue
            if line.startswith("  instance: ") or line.startswith("  from: "):
                continue
            if cur and stream == "out" and yavs:
                # yavs prints sim1's format on stdout (cli-contract), the process trace last.
                t = FMT1_TRACE.match(line)
                if t:
                    if t.group(1) == "Process" and cur[3] == "-":
                        cur[3] = process_path(line, t, True, names)
                    flush()
                else:
                    cur[4] += "\n" + line
                continue
            if cur and stream == "err":
                t = FMT1_TRACE.match(line)
                if t:
                    if t.group(1) == "Process" and cur[3] == "-":
                        cur[3] = process_path(line, t, yavs, names)
                elif not FMT1_SNIP.match(line):
                    cur[4] += "\n" + line
                continue
            flush()
            if stream == "out":
                outl.append("out\t" + esc(line))
            elif line.strip():
                outl.append("err\t" + esc(line))
        flush()
    # sim1's fatal runtime errors carry their text in the header: message kept
    return ["exit\t%d" % rc] + diags + outl


WALLCLOCK = re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?")


def mask(lines, ignore):
    if "wallclock" in ignore:  # time-of-day text (ISO timestamps) differs when two runs straddle a second
        lines = [WALLCLOCK.sub("<wallclock>", l) for l in lines]
    if "errexit" in ignore and lines[0] == "exit\t1" and not any(
            l.startswith(("diag\tfailure\t", "diag\tfatal\t")) for l in lines):
        lines = ["exit\t0"] + lines[1:]  # sim1 exits 1 after `error` severity reports, sim2 0
    res, keys = [], []
    for l in lines:
        f = l.split("\t")
        if f[0] == "diag" and len(f) == 6:
            if "delta" in ignore: f[3] = "-"
            if "path" in ignore: f[4] = "-"
            if SIM1_UNLABELLED.search(f[4]): f[4] = "-"
            if "fatalmsg" in ignore and f[1] == "fatal": f[2] = f[3] = f[5] = "-"
            if "time" in ignore: f[2] = "-"
        if f[0] == "err" and "stderr" in ignore:
            continue
        keys.append((f[2], f[3]) if f[0] == "diag" and len(f) == 6 else None)
        res.append("\t".join(f))
    if "order" in ignore:  # same-time(+delta) events: process order is unspecified by the LRM
        out, i = [], 0
        while i < len(res):
            j = i
            while j < len(res) and keys[j] is not None and keys[j] == keys[i]:
                j += 1
            j = max(j, i + 1)
            # With paths, a stable sort by process keeps each process's own order; without
            # them (sim2) only the text is left to sort by.
            # Nor for unlabelled processes, which all have the path "-".
            def by(l):
                path = l.split("\t")[4]
                return l if "path" in ignore or path == "-" else path
            out += sorted(res[i:j], key=by) if keys[i] is not None else res[i:j]
            i = j
        res = out
    return res


# ---------------------------------------------------------------- per test
def expected_path(vhd):
    return vhd.with_suffix(".expected")


def read_expected(vhd):
    """The reference text: `.expected`, or `.expected.gz` for outputs over GZ_MIN bytes."""
    ep = expected_path(vhd)
    if ep.exists():
        return ep.read_text()
    gz = ep.with_name(ep.name + ".gz")
    return gzip.decompress(gz.read_bytes()).decode() if gz.exists() else None


def write_expected(vhd, text):
    ep = expected_path(vhd)
    gz = ep.with_name(ep.name + ".gz")
    for p in (ep, gz):
        p.unlink(missing_ok=True)
    if len(text) > GZ_MIN:
        gz.write_bytes(gzip.compress(text.encode(), 9, mtime=0))
    else:
        ep.write_text(text)


def one(vhd, args, template, ignore):
    res = _one(vhd, args, template, ignore)
    if res["ok"]:
        drop(CACHE / args.candidate_id / vhd.relative_to(CORPUS).with_suffix(""))
    return res


def _one(vhd, args, template, ignore):
    rel = vhd.relative_to(CORPUS)
    hdr = parse_header(vhd)
    base = CACHE / args.candidate_id / rel.with_suffix("")
    res = {"name": str(rel), "ok": True, "msg": ""}
    hand = hdr["ref"] == "hand"  # .expected maintained by hand: sim1 is known wrong here
    ignore = ignore | set(hdr["ignore"].split(",")) - {""}  # per-test additions
    if hdr["relaxed"] is not None:  # a bash template gets the yavs switch
        hdr["relaxed_flag"] = RELAXED.get(args.candidate) or simconf.get(args.candidate, "difftest_relaxed", "--relaxed")
    if hand and args.candidate == BLESS_REF:
        return {**res, "msg": "skipped, hand-maintained .expected"}
    try:
        outs = []
        thread_list = args.threads if "{threads}" in template or "{threads}" in args.candidate else [1]
        for th in thread_list:
            rc, out, err = run(template, vhd, hdr, base / f"t{th}", th, args.shuffle, not args.no_sandbox)
            if rc == 124:
                return {**res, "ok": False, "msg": f"timeout after {TIMEOUT}s"}
            if rc in (RC_ANALYSE, RC_ELAB) and hdr["exit"] != rc:
                return {**res, "ok": False, "msg": f"{'analysis' if rc == RC_ANALYSE else 'elaboration'} failed:\n" + (err or out)[:1500],
                        "stage": "analysis" if rc == RC_ANALYSE else "elab", "raw": err or out}
            outs.append(normalise(rc, out, err, yavs="YAVS_BIN" in template))
        if args.bless:
            if hand:
                return {**res, "msg": "skipped, hand-maintained .expected"}
            if outs[0][0] != "exit\t%d" % hdr["exit"]:
                return {**res, "ok": False, "msg": f"bless refused: exit {outs[0][0]} but header says exit={hdr['exit']}"}
            write_expected(vhd, "\n".join(outs[0]) + "\n")
            return {**res, "msg": "blessed"}
        text = read_expected(vhd)
        if text is None:
            return {**res, "ok": False, "msg": "no .expected (run with --bless using --candidate sim1)"}
        want = mask(text.splitlines(), ignore)
        problems = []
        for th, o in zip(thread_list, outs):
            got = mask(o, ignore)
            if got != want:
                problems.append(f"threads={th} differs from expected:\n" + "\n".join(
                    difflib.unified_diff(want, got, "expected", "got", lineterm="", n=1)))
            if o != outs[0]:
                problems.append(f"threads={th} differs from threads={thread_list[0]}:\n" + "\n".join(
                    difflib.unified_diff(outs[0], o, f"t{thread_list[0]}", f"t{th}", lineterm="", n=1)))
        if problems:
            res.update(ok=False, msg="\n".join(problems))
        return res
    except Exception as e:  # report, never hide
        return {**res, "ok": False, "msg": f"harness error: {e!r}"}


def candidate_error(cand):
    """Why `cand` cannot run at all (checked before the first test), or None."""
    if cand in TEMPLATES:
        if not shutil.which(os.environ.get("YAVS_BIN") or "yavs"):
            return f"--candidate {cand}: yavs not found: set YAVS_BIN to the yavs binary or put yavs on PATH"
    elif not simconf.get(cand, "difftest") and re.fullmatch(r"[\w-]+", cand):  # a bare word is a label
        near = difflib.get_close_matches(cand, [*TEMPLATES, *simconf.labels()], 1)
        return (f"--candidate {cand}: no such label: it has no `difftest` key in tools/sims.local.conf"
                + (f" (did you mean {near[0]}?)" if near else ""))
    return None


def main():
    global CORPUS
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--candidate", default=BLESS_REF, help="a reference label (sim1, sim2, ...), yavs (the default tier), yavs-interp, yavs-auto, yavs-auto-warm, yavs-clift, yavs-clift-auto or a bash command template (see README)")
    ap.add_argument("--bless", action="store_true", help="regenerate .expected from sim1 (candidate must be sim1)")
    ap.add_argument("--jobs", type=int, default=8, help=f"parallel simulations (max {MAX_JOBS})")
    ap.add_argument("--filter", default="", help="regex on the corpus-relative path")
    ap.add_argument("--exclude", default="", help="regex on the corpus-relative path: skip these (a gc-stress build: '^composite/aggregate_fill', #852)")
    ap.add_argument("--threads", type=lambda s: [1] + [int(x) for x in s.split(",") if x and int(x) != 1],
                    default=[1], help="candidate thread counts to compare, e.g. 4 (runs 1 and 4); needs {threads} in the template")
    ap.add_argument("--shuffle", default="", help="seed passed to the candidate as {shuffle}/{shuffle_flag}")
    ap.add_argument("--ignore", default=None, help="comma list of: delta,path,fatalmsg,order,errexit,time,stderr,wallclock (default depends on candidate)")
    ap.add_argument("--corpus", type=Path, default=CORPUS)
    ap.add_argument("--no-sandbox", action="store_true", help="skip systemd-run (debugging only)")
    ap.add_argument("--json", type=Path, help="write one JSON result per test (stage, message) to this file")
    ap.add_argument("--list", action="store_true")
    ap.add_argument("-v", "--verbose", action="store_true")
    args = ap.parse_args()
    CORPUS = args.corpus.resolve()
    if args.bless and args.candidate != BLESS_REF:
        sys.exit(f"--bless requires --candidate {BLESS_REF}")
    template = TEMPLATES.get(args.candidate) or simconf.get(args.candidate, "difftest") or args.candidate
    known = args.candidate in TEMPLATES or simconf.get(args.candidate, "difftest")
    args.candidate_id = args.candidate if known else "custom-%x" % zlib.crc32(args.candidate.encode())
    default_ignore = DEFAULT_IGNORE.get(args.candidate) or simconf.get(args.candidate, "difftest_ignore", "")
    ignore = set((default_ignore if args.ignore is None else args.ignore).split(","))
    tests = sorted(p for p in CORPUS.rglob("*.vhd") if re.search(args.filter, str(p.relative_to(CORPUS))) and not (args.exclude and re.search(args.exclude, str(p.relative_to(CORPUS)))))
    if args.list:
        print("\n".join(str(p.relative_to(CORPUS)) for p in tests)); return
    setup_error = candidate_error(args.candidate)
    if setup_error:
        sys.exit(setup_error)
    jobs = max(1, min(args.jobs, MAX_JOBS))
    fails, results = 0, []
    guard(CACHE)
    with cf.ThreadPoolExecutor(jobs) as ex:
        try:
            for r in ex.map(lambda p: one(p, args, template, ignore), tests):
                results.append(r)
                if r["ok"]:
                    if args.verbose or args.bless:
                        print(f"PASS {r['name']}" + (f" ({r['msg']})" if r["msg"] else ""))
                else:
                    fails += 1
                    print(f"FAIL {r['name']}\n" + "\n".join("    " + l for l in r["msg"].splitlines()[:40]))
        except BaseException:  # interrupt: skip the queued tests, let the running ones finish
            ex.shutdown(wait=True, cancel_futures=True)
            raise
    if args.json:
        import json
        args.json.write_text("\n".join(json.dumps(r) for r in results) + "\n")
    print(f"{len(tests) - fails}/{len(tests)} passed (candidate={args.candidate}, ignore={','.join(sorted(ignore - {''})) or 'none'})")
    sys.exit(1 if fails else 0)


if __name__ == "__main__":
    main()
