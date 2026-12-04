//! Executed-op counting of the predecoded dispatch loop (`exec::run_ops`).
//!
//! Debug builds count the ops executed (`ops_executed`), for the work-counter tests of
//! `crates/yavs/tests/perf.rs`. The `op-census` feature (any profile) also keeps a table of ops
//! and of adjacent executed pairs (`dump`), to choose fusions from data. In a release build
//! without the feature `tick` is empty: no cost. Only interpreted ops are counted, none that run
//! as compiled code.

use crate::pre::Op;
use yavs_ir::Inst;

#[cfg(any(debug_assertions, feature = "op-census"))]
static OPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Op `k` of `ops` about to execute; `insts` is the function's IR, which a generic `Op::Step` names,
/// and `name` the function's (the table of ops by function).
#[cfg_attr(not(any(debug_assertions, feature = "op-census")), allow(dead_code))]
#[inline(always)]
pub(crate) fn tick(ops: &[Op], k: usize, insts: &[Inst], name: &str) {
    let _ = (ops, k, insts, name);
    #[cfg(any(debug_assertions, feature = "op-census"))]
    {
        OPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        #[cfg(feature = "op-census")]
        table::hit(ops, k, insts, name);
    }
}

/// A `Machine::load_slow` of this address space, counted against the op that is running
/// (`op-census`: the table "slow loads").
#[inline(always)]
pub(crate) fn slow_load(sp: u8) {
    #[cfg(feature = "op-census")]
    table::slow(sp);
    #[cfg(not(feature = "op-census"))]
    let _ = sp;
}

/// The ops executed so far in this process; `None` in a release build without `op-census`.
pub fn ops_executed() -> Option<u64> {
    #[cfg(any(debug_assertions, feature = "op-census"))]
    return Some(OPS.load(std::sync::atomic::Ordering::Relaxed));
    #[cfg(not(any(debug_assertions, feature = "op-census")))]
    None
}

#[cfg(any(debug_assertions, feature = "op-census"))]
static LEAN_LATE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A lean call by the wider rule (`Pre::late`): parameter slots written, unread ones skipped.
#[inline(always)]
pub(crate) fn lean_late() {
    #[cfg(any(debug_assertions, feature = "op-census"))]
    LEAN_LATE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// The calls `lean_late` counted; `None` in a release build without `op-census`.
pub fn lean_late_calls() -> Option<u64> {
    #[cfg(any(debug_assertions, feature = "op-census"))]
    return Some(LEAN_LATE.load(std::sync::atomic::Ordering::Relaxed));
    #[cfg(not(any(debug_assertions, feature = "op-census")))]
    None
}

#[cfg(any(debug_assertions, feature = "op-census"))]
static BOOKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A return of the watching loop that named its caller for the sampler (`exec::book_return`).
#[inline(always)]
pub(crate) fn booked_return() {
    #[cfg(any(debug_assertions, feature = "op-census"))]
    BOOKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Those returns so far (the work counter `booked_returns`); `None` as `ops_executed`.
pub fn booked_returns() -> Option<u64> {
    #[cfg(any(debug_assertions, feature = "op-census"))]
    return Some(BOOKED.load(std::sync::atomic::Ordering::Relaxed));
    #[cfg(not(any(debug_assertions, feature = "op-census")))]
    None
}

#[cfg(any(debug_assertions, feature = "op-census"))]
static ARMS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A call taken through an interpreter arm (`Op::Arm`).
#[inline(always)]
pub(crate) fn arm_entered() {
    #[cfg(any(debug_assertions, feature = "op-census"))]
    ARMS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Those calls so far (the work counter `arm_entries`); `None` as `ops_executed`.
pub fn arm_entries() -> Option<u64> {
    #[cfg(any(debug_assertions, feature = "op-census"))]
    return Some(ARMS.load(std::sync::atomic::Ordering::Relaxed));
    #[cfg(not(any(debug_assertions, feature = "op-census")))]
    None
}

#[cfg(any(debug_assertions, feature = "op-census"))]
static TIER_SKIPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// An entry into compiled code `Machine::tier_go` did not make: the op is no entry of it.
#[inline(always)]
pub(crate) fn tier_skip() {
    #[cfg(any(debug_assertions, feature = "op-census"))]
    TIER_SKIPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Those entries so far (the work counter `tier_skips`); `None` as `ops_executed`.
pub fn tier_skips() -> Option<u64> {
    #[cfg(any(debug_assertions, feature = "op-census"))]
    return Some(TIER_SKIPS.load(std::sync::atomic::Ordering::Relaxed));
    #[cfg(not(any(debug_assertions, feature = "op-census")))]
    None
}

#[cfg(any(debug_assertions, feature = "op-census"))]
static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A frame pushed above another: an interpreted subprogram call.
#[inline(always)]
pub(crate) fn call() {
    #[cfg(any(debug_assertions, feature = "op-census"))]
    CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Those calls so far (the work counter `calls`); `None` as `ops_executed`.
pub fn calls() -> Option<u64> {
    #[cfg(any(debug_assertions, feature = "op-census"))]
    return Some(CALLS.load(std::sync::atomic::Ordering::Relaxed));
    #[cfg(not(any(debug_assertions, feature = "op-census")))]
    None
}

static IEEE_ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
static IEEE: std::sync::Mutex<Option<std::collections::HashMap<String, u64>>> =
    std::sync::Mutex::new(None);

/// Whether the general paths of the `ieee` natives are counted (`YAVS_COUNTERS` set, every
/// build): one load per general path when off.
#[inline]
pub(crate) fn ieee_on() -> bool {
    *IEEE_ON.get_or_init(|| std::env::var_os("YAVS_COUNTERS").is_some())
}

static IMPLICIT_ELEMS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `n` elements of an array the natives of `implicit.rs` decoded or encoded one by one
/// (`read_arr`, `write_arr`, the string-like rows of `native.rs` `composite_text`), counted under
/// `YAVS_COUNTERS` (every build): the work counter
/// `implicit_elems`, which the operator matrix bounds at 0 on its word-wise rows.
#[inline]
pub(crate) fn implicit_elems(n: u64) {
    if ieee_on() {
        IMPLICIT_ELEMS.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    }
}

static TWO_LIT_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A call of `yavs.two.lit`, `lit_code` or `lit_rec`, counted under `YAVS_COUNTERS`: the work
/// counter `two_lit_calls`.
#[inline]
pub(crate) fn two_lit_call() {
    if ieee_on() {
        TWO_LIT_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The calls [`two_lit_call`] counted so far.
pub fn two_lit_calls_total() -> u64 {
    TWO_LIT_CALLS.load(std::sync::atomic::Ordering::Relaxed)
}

static LIT_REC_MAPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A value `yavs.two.lit_rec` mapped (not taken from its cache), counted under `YAVS_COUNTERS`:
/// the work counter `two_lit_rec_mapped`.
#[inline]
pub(crate) fn lit_rec_mapped() {
    if ieee_on() {
        LIT_REC_MAPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The values [`lit_rec_mapped`] counted so far.
pub fn lit_rec_mapped_total() -> u64 {
    LIT_REC_MAPPED.load(std::sync::atomic::Ordering::Relaxed)
}

static TWO_MAP_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A call of `yavs.two.map` (a composite read from outside two-state code mapped), counted under
/// `YAVS_COUNTERS`: the work counter `two_map_calls`.
#[inline]
pub(crate) fn two_map_call() {
    if ieee_on() {
        TWO_MAP_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The calls [`two_map_call`] counted so far.
pub fn two_map_calls_total() -> u64 {
    TWO_MAP_CALLS.load(std::sync::atomic::Ordering::Relaxed)
}

/// The elements [`implicit_elems`] counted so far.
pub fn implicit_elems_total() -> u64 {
    IMPLICIT_ELEMS.load(std::sync::atomic::Ordering::Relaxed)
}

/// The key of a native `ieee` symbol without the body's function id, which moves with any
/// change of the library.
fn ieee_key(symbol: &str) -> Option<&str> {
    let k = yavs_ir::ieee::symbol_key(symbol)?;
    Some(k.split_once('@').map_or(k, |k| k.0))
}

/// One call of the native `symbol` that ran its general path or gave the call back.
#[cold]
#[inline(never)]
pub(crate) fn note_ieee(symbol: &str) {
    let Some(key) = ieee_key(symbol) else {
        return;
    };
    *IEEE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_or_insert_with(Default::default)
        .entry(key.to_string())
        .or_insert(0) += 1;
}

/// Per native `ieee` key of `prog`, the calls that ran the general path (the work counters
/// `ieee_general.<key>`, 0 included), by key.
pub fn ieee_general(prog: &yavs_ir::Program) -> Vec<(String, u64)> {
    let counts = IEEE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .unwrap_or_default();
    let mut keys: Vec<String> = prog
        .natives
        .iter()
        .filter_map(|(_, n)| ieee_key(&n.symbol))
        .map(str::to_string)
        .collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .map(|k| {
            let n = counts.get(&k).copied().unwrap_or(0);
            (k, n)
        })
        .collect()
}

/// Print the census (the `top` most frequent ops and pairs) to stderr; nothing without
/// `op-census`.
pub fn dump(top: usize) {
    #[cfg(feature = "op-census")]
    table::dump(top);
    #[cfg(not(feature = "op-census"))]
    let _ = top;
}

#[cfg(feature = "op-census")]
mod table {
    use super::{Inst, Op};
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::hash::{BuildHasherDefault, Hasher};
    use std::mem::{Discriminant, discriminant};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    /// An op by its variant; a generic step by the variant of the IR instruction it runs.
    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum Key {
        Op(Discriminant<Op>),
        Step(Discriminant<Inst>),
    }

    /// Multiplicative hash: the census hashes once or twice per executed op.
    #[derive(Default)]
    struct Fx(u64);
    impl Hasher for Fx {
        fn finish(&self) -> u64 {
            self.0
        }
        fn write(&mut self, b: &[u8]) {
            for &x in b {
                self.0 = (self.0.rotate_left(5) ^ u64::from(x)).wrapping_mul(0x517c_c1b7_2722_0a95);
            }
        }
    }
    type Map<K> = HashMap<K, u64, BuildHasherDefault<Fx>>;

    #[derive(Default)]
    struct Local {
        ops: Map<Key>,
        /// Nanoseconds from the end of the census work of an op to the start of the next one's
        /// (the op's own work, plus the clock reads), by op.
        ns: Map<Key>,
        pairs: Map<(Key, Key)>,
        /// The pairs where the second op follows the first in the code.
        falls: Map<(Key, Key)>,
        /// A sample of each key, to name it when the table is printed.
        names: HashMap<Key, String>,
        /// `load_slow` calls by running op and address space.
        slow: Map<(Key, u8)>,
        /// Ops by function (its code's address: a copy of a process is apart) and op.
        by_fn: Map<(usize, Key)>,
        fn_names: HashMap<usize, String>,
        /// Ops by position: (code, op index).
        at: Map<(usize, usize, Key)>,
    }

    /// The tables of every thread that executed ops (ponytail: a mutex per op, uncontended with
    /// `--threads 1`; the census is for choosing fusions, not for timing).
    static ALL: Mutex<Vec<Arc<Mutex<Local>>>> = Mutex::new(Vec::new());

    thread_local! {
        static MINE: Arc<Mutex<Local>> = {
            let l = Arc::new(Mutex::new(Local::default()));
            ALL.lock().unwrap_or_else(|e| e.into_inner()).push(l.clone());
            l
        };
        static PREV: Cell<Option<Key>> = const { Cell::new(None) };
        /// Where the last op was: the code (address of its ops) and the index.
        static PREV_AT: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
        static LAST: Cell<Option<Instant>> = const { Cell::new(None) };
    }

    pub(super) fn hit(ops: &[Op], k: usize, insts: &[Inst], fname: &str) {
        let now = Instant::now();
        let op = &ops[k];
        let step = match *op {
            Op::Step(pc) => insts.get(pc as usize),
            _ => None,
        };
        let key = match step {
            Some(i) => Key::Step(discriminant(i)),
            None => Key::Op(discriminant(op)),
        };
        let prev = PREV.replace(Some(key));
        // The next op of the same code, not a jump: a fusion of the two is possible.
        let here = (ops.as_ptr() as usize, k);
        // (A fused op skips up to three ops that follow it.)
        let (pp, pk) = PREV_AT.replace(here);
        let fall = pp == here.0 && (1..=3).contains(&k.wrapping_sub(pk));
        let spent = LAST.get().map(|t| now.duration_since(t).as_nanos() as u64);
        MINE.with(|m| {
            let mut m = m.lock().unwrap_or_else(|e| e.into_inner());
            *m.ops.entry(key).or_default() += 1;
            *m.by_fn.entry((here.0, key)).or_default() += 1;
            *m.at.entry((here.0, k, key)).or_default() += 1;
            if !m.fn_names.contains_key(&here.0) {
                m.fn_names
                    .insert(here.0, format!("{fname}@{:x}", here.0 & 0xffffff));
            }
            if let (Some(p), Some(ns)) = (prev, spent) {
                *m.ns.entry(p).or_default() += ns;
            }
            if let Some(p) = prev {
                *m.pairs.entry((p, key)).or_default() += 1;
                if fall {
                    *m.falls.entry((p, key)).or_default() += 1;
                }
            }
            m.names.entry(key).or_insert_with(|| {
                name_of(&match step {
                    Some(i) => format!("Step:{i:?}"),
                    None => format!("{op:?}"),
                })
            });
        });
        LAST.set(Some(Instant::now()));
    }

    pub(super) fn slow(sp: u8) {
        if let Some(k) = PREV.get() {
            MINE.with(|m| {
                let mut m = m.lock().unwrap_or_else(|e| e.into_inner());
                *m.slow.entry((k, sp & 7)).or_default() += 1;
            });
        }
    }

    /// The clock reads and the table update that sit in every op's time, per op.
    fn overhead_ns() -> f64 {
        let mut tot = 0u128;
        let n = 200_000;
        let mut last = Instant::now();
        for _ in 0..n {
            let now = Instant::now();
            tot += now.duration_since(last).as_nanos();
            last = Instant::now();
        }
        tot as f64 / n as f64
    }

    /// `Step:Load { .. }` to `Step:Load`, `LoadSlot8 { .. }` to `LoadSlot8`.
    fn name_of(s: &str) -> String {
        let end = s
            .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))
            .unwrap_or(s.len());
        s[..end].to_string()
    }

    pub(super) fn dump(top: usize) {
        // `YAVS_CENSUS_TOP=N`: print N rows of each table instead of the default.
        let top = std::env::var("YAVS_CENSUS_TOP")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(top);
        let mut ops: HashMap<Key, u64> = HashMap::new();
        let mut ns: HashMap<Key, u64> = HashMap::new();
        let mut pairs: HashMap<(Key, Key), u64> = HashMap::new();
        let mut falls: HashMap<(Key, Key), u64> = HashMap::new();
        let mut names: HashMap<Key, String> = HashMap::new();
        let mut slow: HashMap<(Key, u8), u64> = HashMap::new();
        let mut by_fn: HashMap<(String, Key), u64> = HashMap::new();
        let mut fns: HashMap<String, u64> = HashMap::new();
        let mut at: HashMap<(String, usize, Key), u64> = HashMap::new();
        for l in ALL.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            let l = l.lock().unwrap_or_else(|e| e.into_inner());
            for (k, n) in &l.ops {
                *ops.entry(*k).or_default() += n;
            }
            for (k, n) in &l.ns {
                *ns.entry(*k).or_default() += n;
            }
            for (k, n) in &l.pairs {
                *pairs.entry(*k).or_default() += n;
            }
            for (k, n) in &l.falls {
                *falls.entry(*k).or_default() += n;
            }
            for (k, n) in &l.slow {
                *slow.entry(*k).or_default() += n;
            }
            for (k, s) in &l.names {
                names.entry(*k).or_insert_with(|| s.clone());
            }
            for ((at, k), n) in &l.by_fn {
                let f = l.fn_names.get(at).cloned().unwrap_or_default();
                *fns.entry(f.clone()).or_default() += n;
                *by_fn.entry((f, *k)).or_default() += n;
            }
            for ((c, i, k), n) in &l.at {
                let f = l.fn_names.get(c).cloned().unwrap_or_default();
                *at.entry((f, *i, *k)).or_default() += n;
            }
        }
        let total: u64 = ops.values().sum();
        let name = |k: &Key| names.get(k).map_or("?", String::as_str);
        eprintln!(
            "op-census: {total} ops executed, {} distinct ops, {} distinct adjacent pairs",
            ops.len(),
            pairs.len()
        );
        let mut rows: Vec<(String, u64)> =
            ops.iter().map(|(k, n)| (name(k).to_string(), *n)).collect();
        // Ties by name: the table is the same on every run of a deterministic design.
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        print_rows("ops", &rows, total, top);
        let mut rows: Vec<(String, u64)> = pairs
            .iter()
            .map(|((a, b), n)| (format!("{} -> {}", name(a), name(b)), *n))
            .collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        print_rows("pairs", &rows, total, top);
        let mut rows: Vec<(String, u64)> = falls
            .iter()
            .map(|((a, b), n)| (format!("{} -> {}", name(a), name(b)), *n))
            .collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        print_rows(
            "falls (the second op follows the first in the code: fusible)",
            &rows,
            total,
            top,
        );
        let mut rows: Vec<(String, u64)> = fns.into_iter().collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        print_rows("functions (by code: copies apart)", &rows, total, top);
        let mut rows: Vec<(String, u64)> = by_fn
            .iter()
            .map(|((f, k), n)| (format!("{f} {}", name(k)), *n))
            .collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        print_rows("ops by function", &rows, total, top);
        let mut rows: Vec<(String, u64)> = at
            .iter()
            .map(|((f, i, k), n)| (format!("{f} op {i} {}", name(k)), *n))
            .collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        print_rows(
            "ops by position (YAVS_DUMPIR numbers the ops)",
            &rows,
            total,
            top,
        );
        const SPACES: [&str; 8] = [
            "frame",
            "inst",
            "pkg",
            "const",
            "heap",
            "temp",
            "shared",
            "shared_heap",
        ];
        let mut rows: Vec<(String, u64)> = slow
            .iter()
            .map(|((k, sp), n)| (format!("{} from {}", name(k), SPACES[usize::from(*sp)]), *n))
            .collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        print_rows(
            "slow loads (Machine::load_slow by running op and space)",
            &rows,
            total,
            top,
        );
        // Time by op. The clock reads are subtracted (a constant per op); ops whose time includes
        // the kernel (`Suspend`, `Ret` of a process) show it.
        let oh = overhead_ns();
        let mut trows: Vec<(String, f64, u64)> = ops
            .iter()
            .map(|(k, n)| {
                (
                    name(k).to_string(),
                    ns.get(k).copied().unwrap_or(0) as f64 - oh * *n as f64,
                    *n,
                )
            })
            .collect();
        let ttot: f64 = trows.iter().map(|r| r.1.max(0.0)).sum();
        trows.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        eprintln!(
            "op-census: time (clock overhead {oh:.1} ns per op subtracted): ms, percent, ns per op, count"
        );
        for (name, t, n) in trows.iter().take(top) {
            eprintln!(
                "op-census: {:>10.1} {:>6.2}% {:>8.1}  {n:>12}  {name}",
                t / 1e6,
                t.max(0.0) * 100.0 / ttot.max(1.0),
                t / (*n).max(1) as f64
            );
        }
    }

    fn print_rows(what: &str, rows: &[(String, u64)], total: u64, top: usize) {
        eprintln!("op-census: {what}: count, percent of ops, cumulative percent");
        let mut cum = 0;
        for (name, n) in rows.iter().take(top) {
            cum += n;
            eprintln!(
                "op-census: {n:>12} {:>6.2}% {:>6.2}%  {name}",
                *n as f64 * 100.0 / total.max(1) as f64,
                cum as f64 * 100.0 / total.max(1) as f64
            );
        }
    }
}
