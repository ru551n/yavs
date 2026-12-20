//! `yavs-ir` to Cranelift: the same compiled-code contract as the LLVM tier (`yavs-rt`
//! `rt.rs`): `fn(env, regs, mem, pc) -> u32` working on the registers of the interpreter frame,
//! entering at `pc`, executing a subset of the instructions itself and every other instruction
//! in place through the `yavs_rt_step` callback. Compiled code never reports an error itself: a
//! failing inline instruction returns its pc and the interpreter re-executes it.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::mem::{offset_of, size_of};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use cranelift_codegen::inline::{Inline, InlineCommand};
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    self, AbiParam, AliasRegionData, Block, BlockArg, FuncRef, GlobalValue, InstBuilder,
    MemFlagsData, Signature, StackSlot, StackSlotData, StackSlotKind, Type, UserFuncName, Value,
    types,
};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::{CompiledCode, Context};

use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Switch, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{
    DataDescription, DataId, FuncId as ClifId, FuncOrDataId, Linkage, Module, ModuleReloc,
};
use yavs_interp::{
    MEMO_DIR_HITS, MEMO_DIR_NONE, MEMO_DIR_OFF_AT, MEMO_DIR_OFF_SEEN, MEMO_ENT_FUNC, MEMO_ENT_MASK,
    MEMO_ENT_SHIFT, MEMO_ENT_TAB, MEMO_SLOT_AT, MEMO_SLOT_HASH, MEMO_SLOT_KLEN, MEMO_SLOT_VLEN,
    MEMO_SLOT_WORD, space,
};
use yavs_ir::{
    AddrSpace, BoolOp, CheckKind, CmpOp, FOp, FUnOp, Func, FuncId, FuncKind, Inst, IntOp, IntUnOp,
    MemoArg, Program, Reg, Width,
};
use yavs_rt::native::{
    Arg, NativeMemo, call_fits, closed_frame, ieee_fast, ieee_layout, uniform_regs,
};
use yavs_rt::regs::Live;
use yavs_rt::rt::*;

use crate::cache::{HashBytes, Name, Pre, PreInputs, body_key};

const I64: Type = types::I64;
const I32: Type = types::I32;
const I8: Type = types::I8;
const F64: Type = types::F64;

/// Zero `n` bytes (`Inst::Alloc`).
extern "C" fn clift_zero(p: *mut u8, n: u64) {
    // SAFETY: compiled code passes a range inside the temporary area's capacity.
    unsafe { std::ptr::write_bytes(p, 0, n as usize) }
}

/// `yavs_rt_deopt`, printing the frame when `YAVS_CLIFT_TRACE` is set (a measurement knob: how
/// often native frames are materialised).
extern "C" fn clift_deopt(
    env: *mut std::ffi::c_void,
    mem: *mut Mem,
    func: u32,
    pc: u32,
    temp_base: u64,
    nregs: u64,
    slen: u64,
    link: u64,
    regs: *const u64,
) -> *mut u64 {
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *TRACE.get_or_init(|| std::env::var_os("YAVS_CLIFT_TRACE").is_some()) {
        eprintln!("materialise f{func} at pc {pc}");
    }
    // SAFETY: compiled code passes the `Env` and `Mem` it was given.
    unsafe { yavs_rt_deopt(env, mem, func, pc, temp_base, nregs, slen, link, regs) }
}

/// `n` copies of the `size` bytes at `src` from `dst` on (`Inst::Fill`, the pattern of a `NewFrame`);
/// `src` must not overlap the target.
extern "C" fn clift_fill(dst: *mut u8, src: *const u8, n: u64, size: u64) {
    // SAFETY: compiled code passes `n * size` writable bytes at `dst` and `size` readable at `src`.
    unsafe {
        if size == 1 {
            std::ptr::write_bytes(dst, *src, n as usize);
        } else {
            for k in 0..n as usize {
                std::ptr::copy_nonoverlapping(src, dst.add(k * size as usize), size as usize);
            }
        }
    }
}

/// `Inst::LFill` of `n` elements from plane element `i` on: the logic vector whose plane blocks
/// start at `p` set to `code` (0 to 8), a plane word at a time.
extern "C" fn clift_lfill(p: *mut u8, i: u64, n: u64, code: u64) {
    let blocks = (i + n).div_ceil(64) as usize;
    // SAFETY: compiled code passes `blocks * 32` writable bytes at `p` (`Gen::host`).
    let b = unsafe { std::slice::from_raw_parts_mut(p, blocks * 32) };
    let (mut i, mut n) = (i, n);
    while n > 0 {
        let s = i % 64;
        let take = (64 - s).min(n);
        let mask = if take == 64 {
            !0
        } else {
            ((1u64 << take) - 1) << s
        };
        let at = (i / 64) as usize * 32;
        for k in 0..4 {
            let w = &mut b[at + k * 8..at + k * 8 + 8];
            let old = u64::from_le_bytes(w.try_into().expect("8 bytes"));
            let set = if code >> k & 1 == 1 { mask } else { 0 };
            w.copy_from_slice(&(old & !mask | set).to_le_bytes());
        }
        i += take;
        n -= take;
    }
}

/// `memmove` (`Inst::Copy`; ranges may overlap).
extern "C" fn clift_move(d: *mut u8, s: *const u8, n: u64) {
    // SAFETY: compiled code passes ranges `Mem::find` bounded.
    unsafe { std::ptr::copy(s, d, n as usize) }
}

/// Cranelift error text.
pub type Error = String;

/// The error of a compile that the compilation cache could not serve (`Jit::set_cached_only`).
pub const NOT_CACHED: &str = "not in the compilation cache";

/// The prefix of the id symbol of a copy of a subprogram, `yavs.id.<tag>.<id>` (`Jit::slot`).
const SLOT: &str = "yavs.id.";

/// The symbol of the frame-mode code (`kind` `f`) or variant (`n`) of `id`: a copy of a subprogram
/// by its tag, since its callers' stored entries name it and its id differs between runs.
fn symbol(prog: &Program, kind: &str, id: FuncId) -> String {
    let label = prog.label(id);
    match prog.copy_tag(id).filter(|_| prog.is_sub_copy(id)) {
        Some(t) => {
            yavs_rt::perfmap::symbol(kind, prog.base_of(id).0, &format!("c{t:016x}_{label}"))
        }
        None => yavs_rt::perfmap::symbol(kind, id.0, &label),
    }
}

/// A function in the perf map: name, definition, size, and the IR pc of each stretch of its code.
type PerfEntry = (String, ClifId, usize, Vec<(u32, u32, u32)>);

/// A Cranelift JIT module with the runtime callbacks compiled code calls.
pub struct Jit {
    module: JITModule,
    step: ClifId,
    host: ClifId,
    signal: ClifId,
    lcopy: ClifId,
    zero: ClifId,
    mov: ClifId,
    fill: ClifId,
    lfill: ClifId,
    memeq: ClifId,
    arrcmp: ClifId,
    arith: ClifId,
    cat: ClifId,
    layout_into: ClifId,
    free: ClifId,
    new: ClifId,
    deopt: ClifId,
    deopt_slots: ClifId,
    deopt_end: ClifId,
    /// The kernel-facing callbacks of `rt.rs`, in the order of `KERNEL`.
    kernel: [ClifId; 32],
    /// `yavs_rt_host` and the `Deref` of `yavs_rt_fast` through stubs that keep every register
    /// (`cold_stub`).
    cold_host: ClifId,
    cold_deref: ClifId,
    /// `yavs_rt_region` of a held region asked again (`Gen::hold_recheck`), same stub.
    cold_region: ClifId,
    hold_check: ClifId,
    layout_check: ClifId,
    memo_holds: ClifId,
    rare: ClifId,
    steps: ClifId,
    /// Module data by its bytes and whether it is 8-byte aligned.
    tables: HashMap<(Vec<u8>, bool), DataId>,
    /// What a body's reference to module data names in another run (`Name::Data`), by data id.
    table_names: HashMap<u32, Name>,
    sig: Signature,
    /// Calls between compiled functions without a frame in the interpreter (`NatInfo`) and
    /// whether Cranelift inlines them (`YAVS_CLIFT_NATIVE`, `YAVS_CLIFT_INLINE`).
    native_on: bool,
    /// Debugging: the most native variants to make (`YAVS_CLIFT_NATIVE_MAX`).
    native_limit: usize,
    inline_max: usize,
    /// The `Mem` view lives in Cranelift's pinned register (`pin_mem`, `YAVS_CLIFT_PIN`).
    pin: bool,
    /// Per function: its native-frame variant, or `None` when it has none.
    natives: HashMap<FuncId, Option<Rc<NatInfo>>>,
    building: HashSet<FuncId>,
    /// Whether a function is in its own `native_set`, once asked.
    nmemo: NativeMemo,
    /// Every call of a native-frame function goes through `Mem::ntab`, none is direct or inlined
    /// (`YAVS_CLIFT_NTAB=1`: tests of the mixed tiers, where the callee may be LLVM's).
    via_ntab: bool,
    /// `YAVS_CLIFT_PERFMAP=1`: the functions defined and not yet written to `/tmp/perf-<pid>.map`
    /// (name, id, code size), so that `perf report` names the generated code.
    perfmap: Option<Vec<PerfEntry>>,
    /// The runtime's callbacks and whether they are called directly (`near_calls`).
    callbacks: HashSet<u32>,
    near: bool,
    /// The functions the policy compiles with the one being compiled: other callees get no variant
    /// of their own here (they are called through `Mem::ntab`); none: all (`compile`).
    allowed: Option<HashSet<FuncId>>,
    /// Under the policy (`allowed`): how each function called its native callees the first time it
    /// was made, which makes it the same body, and the same key in the cache, every run (#1035).
    routes: crate::cache::Routes,
    /// The frame-mode code `f<id>` defined so far: a function is defined once (a compile that
    /// failed for a probe of the cache may have defined it).
    frames: HashMap<FuncId, ClifId>,
    /// `Generator::cached_only`: a function the compilation cache does not have is not compiled
    /// (`missed` says one was not), and a failure is not remembered as "no variant".
    cached_only: bool,
    missed: bool,
    /// Cranelift's key of the body the last `NOT_CACHED` answer was for, for its pre-key entry.
    missed_clif: Option<[u8; 32]>,
    /// Frame-mode code by its body and the functions and data it refers to: the copies of a process
    /// that are the same code share one definition.
    bodies: HashMap<String, ClifId>,
    /// The target and the switches in a pre-key (`cache::pre_key`); none: this run has no pre-keys.
    pre_target: Option<(String, String)>,
    /// The copy of a subprogram being built (id, tag), for its counters (`cache::note_sub`).
    sub_now: Option<(u32, u64)>,
    /// The id symbols of copies of subprograms (`Jit::slot`): by tag, and the tag of each.
    slots: HashMap<u64, (FuncId, ClifId)>,
    slot_tags: HashMap<u32, u64>,
    /// `YAVS_CLIFT_BLOCKCOV`: the table of the body `lower` made last, and the tables of the
    /// bodies defined and not yet listed at `finalize`.
    last_cov: Option<(DataId, Vec<crate::blockcov::BlockInfo>)>,
    cov_n: u32,
    covs: Vec<(String, String, DataId, Vec<crate::blockcov::BlockInfo>)>,
    /// The addresses of the tables registered, frozen when the module goes (`Drop`).
    cov_at: Vec<usize>,
}

/// The native-frame variant `n<id>` of a function, in the calling convention of the LLVM tier
/// (`native_sig`): its registers and slots live on the native stack, the interpreter has no frame
/// for it, and anything the compiled code cannot finish materialises the frame
/// (`yavs_rt_deopt`).
struct NatInfo {
    id: ClifId,
    /// The `CallFn` adapter `c<id>` for the interpreter's calls (`Tier::call`); none for a nested
    /// function.
    call: Option<ClifId>,
    /// The Cranelift body, for the inliner; made on demand when the variant came from the cache
    /// (`Jit::body_of`).
    body: RefCell<Option<Rc<ir::Function>>>,
    /// The route it was made with: per native callee, direct or not.
    nats: Vec<(FuncId, bool)>,
    /// Its pre-key, part of its direct callers'.
    pre: Option<yavs_cache::Key>,
}

/// What `Jit::build` made or linked.
struct Built {
    fid: ClifId,
    stepped: Vec<String>,
    body: Option<Rc<ir::Function>>,
    nats: Vec<(FuncId, bool)>,
    pre: Option<yavs_cache::Key>,
}

/// What `Jit::native_of` found for a callee.
enum NatVar {
    /// Defined in this module: a direct call, which Cranelift may inline.
    Direct(Rc<NatInfo>),
    /// Being built (a cycle): called through `Mem::ntab` once published.
    Indirect,
    /// No variant can be made.
    No,
}

// SAFETY: the module owns its code memory and is used by one thread at a time (the compile
// thread, or the thread that built it); compiled code is called through plain pointers.
unsafe impl Send for Jit {}

/// Measurement knobs: `YAVS_CLIFT_OPT` (`speed` by default, or `none`), `YAVS_CLIFT_VERIFY` (`1`
/// runs the Cranelift verifier; on in debug builds only), `YAVS_CLIFT_RA` (`backtracking` by
/// default, or `single_pass`).
/// Test aid for debug builds: every function gets a type error only the verifier sees.
#[doc(hidden)]
pub static BREAK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The `Mem` view (parameter `at` of the entry block) in the pinned register: set at the entry,
/// read where it is used, the caller's value back before each return. Without it the view is one
/// value live through the whole function, spilled and reloaded from the stack at most uses (8 bytes
/// each, 8 to 14 percent of the code of big processes). One read serves the uses that follow it in
/// the block (and in blocks that only it reaches) up to the next call, which would spill it;
/// `get_pinned_reg` is a real `mov`, never merged or used as an address by Cranelift. Outside
/// native variants (`adopt`) an unreachable predecessor does not count, so the `Mem` loads after
/// the join of an untaken slow path share their address with those before it and merge.
fn pin_mem(func: &mut ir::Function, at: usize, adopt: bool) {
    use cranelift_codegen::cursor::{Cursor, FuncCursor};
    use cranelift_codegen::entity::EntityRef;
    use cranelift_codegen::flowgraph::ControlFlowGraph;
    let Some(entry) = func.layout.entry_block() else {
        return;
    };
    let mem = func.dfg.block_params(entry)[at];
    let cfg = ControlFlowGraph::with_function(func);
    let n = func.dfg.num_blocks();
    // The blocks the entry reaches: the slow path of an access that never takes it is a block no
    // branch leads to, and is no predecessor of its join.
    let mut live = vec![false; n];
    live[entry.index()] = true;
    let mut todo = vec![entry];
    while let Some(b) = todo.pop() {
        for s in cfg.succ_iter(b) {
            if !std::mem::replace(&mut live[s.index()], true) {
                todo.push(s);
            }
        }
    }
    // Each block's instructions, before the entry's own reads are added.
    let blocks: Vec<(ir::Block, Vec<ir::Inst>)> = func
        .layout
        .blocks()
        .map(|b| (b, func.layout.block_insts(b).collect()))
        .collect();
    // The pinned-register read live at the end of each block, once the block is done.
    let mut out: Vec<Option<ir::Value>> = vec![None; n];
    let mut pos = FuncCursor::new(func);
    pos.goto_first_insertion_point(entry);
    let saved = (!adopt).then(|| {
        let v = pos.ins().get_pinned_reg(I64);
        pos.ins().set_pinned_reg(mem);
        v
    });
    for (b, insts) in blocks {
        // A block with one predecessor, already done, continues its read (it dominates the block).
        let mut preds = cfg.pred_iter(b).filter(|p| adopt || live[p.block.index()]);
        let mut cur = match (preds.next(), preds.next()) {
            (Some(p), None) if p.block != b => out[p.block.index()],
            _ => None,
        };
        for inst in insts {
            let loc = pos.func.srcloc(inst);
            pos.goto_inst(inst);
            pos.set_srcloc(loc);
            let op = pos.func.dfg.insts[inst].opcode();
            if op == ir::Opcode::Return
                && let Some(saved) = saved
            {
                pos.ins().set_pinned_reg(saved);
            }
            let uses = pos.func.dfg.inst_args(inst).contains(&mem);
            if uses {
                let m = *cur.get_or_insert_with(|| pos.ins().get_pinned_reg(I64));
                for v in pos.func.dfg.inst_args_mut(inst) {
                    if *v == mem {
                        *v = m;
                    }
                }
            }
            if op.is_call() {
                cur = None;
            }
        }
        out[b.index()] = cur;
    }
}

/// The registers pointer of frame-mode code (entry parameter 1) read from the frame's first slot,
/// where the entry stored it, by each block up to its next call: one value live through the whole
/// function was spilled at the top of the frame and reloaded with a 4-byte offset at most uses.
fn stack_regs(func: &mut ir::Function) {
    use cranelift_codegen::cursor::{Cursor, FuncCursor};
    let Some(entry) = func.layout.entry_block() else {
        return;
    };
    let regs = func.dfg.block_params(entry)[1];
    let Some(slot) = func.sized_stack_slots.keys().next() else {
        return;
    };
    let blocks: Vec<(ir::Block, Vec<ir::Inst>)> = func
        .layout
        .blocks()
        .map(|b| (b, func.layout.block_insts(b).collect()))
        .collect();
    let mut pos = FuncCursor::new(func);
    let mut first = true;
    for (_, insts) in blocks {
        let mut cur = None;
        for inst in insts {
            let uses = pos.func.dfg.inst_args(inst).contains(&regs);
            // (The entry's store of the parameter itself.)
            if uses && first && pos.func.dfg.insts[inst].opcode() == ir::Opcode::Store {
                first = false;
                continue;
            }
            if uses {
                let loc = pos.func.srcloc(inst);
                pos.goto_inst(inst);
                pos.set_srcloc(loc);
                let v = *cur.get_or_insert_with(|| pos.ins().stack_load(I64, I64, slot, 0));
                for a in pos.func.dfg.inst_args_mut(inst) {
                    if *a == regs {
                        *a = v;
                    }
                }
            }
            if pos.func.dfg.insts[inst].opcode().is_call() {
                cur = None;
            }
        }
    }
}

/// Marks in `to` the blocks the branches made since instruction `seen` lead to, and moves
/// `seen` to the end.
fn branched_to(func: &ir::Function, to: &mut Vec<bool>, seen: &mut usize) {
    let dfg = &func.dfg;
    to.resize(dfg.num_blocks(), false);
    for i in *seen..dfg.num_insts() {
        let d = &dfg.insts[ir::Inst::from_u32(i as u32)];
        for t in d.branch_destination(&dfg.jump_tables, &dfg.exception_tables) {
            to[t.block(&dfg.value_lists).as_u32() as usize] = true;
        }
    }
    *seen = dfg.num_insts();
}

/// Per pc, whether it starts a block no cycle of the block graph reaches (`leader`: the block
/// starts; `targets`: the block starts an instruction jumps to; `jumps`: it does not fall through).
fn once_blocks(
    f: &Func,
    leader: &[bool],
    targets: &dyn Fn(&Inst) -> Vec<usize>,
    jumps: &dyn Fn(&Inst) -> bool,
) -> Vec<bool> {
    let n = f.code.len();
    let starts: Vec<usize> = (0..n).filter(|&i| leader[i]).collect();
    let mut node = vec![usize::MAX; n + 1];
    for (k, &s) in starts.iter().enumerate() {
        node[s] = k;
    }
    let m = starts.len();
    let succ: Vec<Vec<usize>> = (0..m)
        .map(|k| {
            let end = starts.get(k + 1).copied().unwrap_or(n);
            let last = &f.code[end - 1];
            let mut to = targets(last);
            if !jumps(last) && end < n {
                to.push(end);
            }
            to.into_iter()
                .filter_map(|t| node.get(t).copied())
                .filter(|&t| t < m)
                .collect()
        })
        .collect();
    // The strongly connected parts (two passes of depth-first search), then what a cyclic one reaches.
    let mut pred: Vec<Vec<usize>> = vec![Vec::new(); m];
    for (k, ss) in succ.iter().enumerate() {
        for &t in ss {
            pred[t].push(k);
        }
    }
    let mut order = Vec::with_capacity(m);
    let mut seen = vec![false; m];
    for r in 0..m {
        if seen[r] {
            continue;
        }
        seen[r] = true;
        let mut stack = vec![(r, 0usize)];
        while let Some(&mut (v, ref mut i)) = stack.last_mut() {
            if let Some(&w) = succ[v].get(*i) {
                *i += 1;
                if !seen[w] {
                    seen[w] = true;
                    stack.push((w, 0));
                }
            } else {
                order.push(v);
                stack.pop();
            }
        }
    }
    let mut comp = vec![usize::MAX; m];
    let mut size = Vec::new();
    for &r in order.iter().rev() {
        if comp[r] != usize::MAX {
            continue;
        }
        let c = size.len();
        size.push(0usize);
        let mut stack = vec![r];
        comp[r] = c;
        while let Some(v) = stack.pop() {
            size[c] += 1;
            for &w in &pred[v] {
                if comp[w] == usize::MAX {
                    comp[w] = c;
                    stack.push(w);
                }
            }
        }
    }
    let mut kept = vec![false; m];
    let mut stack: Vec<usize> = (0..m)
        .filter(|&k| size[comp[k]] > 1 || succ[k].contains(&k))
        .collect();
    for &k in &stack {
        kept[k] = true;
    }
    while let Some(v) = stack.pop() {
        for &w in &succ[v] {
            if !kept[w] {
                kept[w] = true;
                stack.push(w);
            }
        }
    }
    let mut once = vec![false; n];
    for (k, &s) in starts.iter().enumerate() {
        once[s] = !kept[k];
    }
    once
}

/// `YAVS_CLIFT_HOLD_CHECK` (always in debug builds): every access through a held region is checked
/// against the lookup (`yavs_rt_hold_check`).
fn hold_check() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        cfg!(debug_assertions) || std::env::var_os("YAVS_CLIFT_HOLD_CHECK").is_some()
    })
}

/// `YAVS_CLIFT_LAYOUT_CHECK` (always in debug builds): every layout word computed in the code is
/// checked against the interpreter's layout memo (`yavs_rt_layout_check`).
fn layout_check() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        cfg!(debug_assertions) || std::env::var_os("YAVS_CLIFT_LAYOUT_CHECK").is_some()
    })
}

/// The mutation test of `Gen::dyn_layout` (debug builds, `crates/yavs-clift/tests/layout_words.rs`):
/// 1 drops the direction test, 2 the overflow tests, 3 only the test of a length of at most
/// `DYN_LAYOUT_LEN`, on which the bounds that drop overflow tests rest. A mutant generates no
/// check (`yavs_rt_layout_check` would abort the test that looks for the difference).
pub static LAYOUT_MUTANT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

fn layout_mutant(m: u8) -> bool {
    cfg!(debug_assertions) && LAYOUT_MUTANT.load(Ordering::Relaxed) == m
}

/// `YAVS_CLIFT_HOLD_DROP` (debug builds, the mutation test of `crates/yavs/tests/clift_hold.rs`):
/// regions are not asked again after a call.
fn hold_mutant() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| cfg!(debug_assertions) && std::env::var_os("YAVS_CLIFT_HOLD_DROP").is_some())
}

/// `YAVS_CLIFT_DEREF_MUTANT` (debug builds, the mutation test of
/// `crates/yavs/tests/clift_deref_reuse.rs`): `stale` reuses a `Deref`'s object whatever ran
/// since, `nocmp` takes a handle loaded from the same slot as the same without comparing.
fn deref_mutant() -> Option<&'static str> {
    static ON: std::sync::OnceLock<Option<&'static str>> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let v = std::env::var("YAVS_CLIFT_DEREF_MUTANT").ok()?;
        cfg!(debug_assertions).then_some(())?;
        ["stale", "nocmp"].into_iter().find(|m| *m == v)
    })
}

/// `YAVS_CLIFT_NO_PROOFS=1`: arithmetic keeps its overflow tests where intervals prove them away.
/// The largest object offset an `Index` with a run-time position lets through when its base's
/// offset is a constant: one test of the position, and room for constant offsets after it.
const IDX_LIMIT: u64 = 0xffff_ffff - 0xffff;

fn no_proofs() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("YAVS_CLIFT_NO_PROOFS").is_some())
}

/// Test aid of debug builds (`YAVS_CLIFT_RESULT_LEAVE=1`): the `LCopy` of a result copied from its
/// words takes its slow path, so the interpreter reads the words `fill_result` stored.
fn result_leave() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    cfg!(debug_assertions)
        && *ON.get_or_init(|| std::env::var_os("YAVS_CLIFT_RESULT_LEAVE").is_some_and(|v| v == "1"))
}

/// Whether the machine code carries the IR pc of each stretch (`YAVS_CLIFT_CODEDIR` set).
fn srcmap() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("YAVS_CLIFT_CODEDIR").is_some())
}

/// `YAVS_CLIFT_BLOCKCOV=<dir>` (a measurement switch, `blockcov.rs`): every block entry of the
/// generated code stores a byte into a table of its body.
fn blockcov() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("YAVS_CLIFT_BLOCKCOV").is_some())
}

fn flag(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

/// Calls of the runtime's callbacks are `call rel32` when all the code arena is within reach of
/// the executable (`yavs_rt::hugezone::reserve` places it there): an indirect call through a GOT
/// entry mispredicted whenever the branch target buffer had lost it. A far arena keeps the GOT
/// call (a veneer per call, cranelift-jit's way out of range, mispredicted more). Set per JIT.
static NEAR_CALLS: AtomicBool = AtomicBool::new(false);

/// Whether this process's code arena reaches the runtime with direct calls.
fn arena_near() -> bool {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    return crate::hugearena::near(yavs_rt_step as *const () as usize);
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    false
}

/// How compiled code calls the runtime (`--verbose`): `direct` or `indirect`.
pub fn runtime_calls() -> &'static str {
    if NEAR_CALLS.load(Ordering::Relaxed) {
        "direct"
    } else {
        "indirect"
    }
}

/// Mark `func`'s references to the callbacks colocated (`near`, `NEAR_CALLS`).
fn near_calls(func: &mut ir::Function, callbacks: &HashSet<u32>, near: bool) {
    if !near {
        return;
    }
    for d in func.stencil.dfg.ext_funcs.values_mut() {
        if let ir::ExternalName::User(r) = d.name {
            let n = &func.params.user_named_funcs()[r];
            d.colocated |= n.namespace == 0 && callbacks.contains(&n.index);
        }
    }
}

/// A stub `name` of the convention that keeps every register, around a callback of a cold path that
/// comes back to the hot path: without a call that clobbers, the hot path does not spill what it
/// holds over that block. The callback gets the stub's parameters, with the constants `fixed`
/// (position, value, type) in between; its result goes to `Mem::cold_ret`, the parameter at `mem`
/// being the `Mem`.
fn cold_stub(
    module: &mut JITModule,
    name: &str,
    callback: ClifId,
    params: &[Type],
    mem: usize,
    fixed: &[(usize, i64, Type)],
    listed: &mut Vec<PerfEntry>,
) -> Result<ClifId, Error> {
    let mut ctx = module.make_context();
    let mut fctx = FunctionBuilderContext::new();
    ctx.func.signature.call_conv = CallConv::PreserveAll;
    ctx.func
        .signature
        .params
        .extend(params.iter().map(|&t| AbiParam::new(t)));
    let fr = module.declare_func_in_func(callback, &mut ctx.func);
    ctx.func.dfg.ext_funcs[fr].colocated = NEAR_CALLS.load(Ordering::Relaxed);
    {
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fctx);
        let e = b.create_block();
        b.append_block_params_for_function_params(e);
        b.switch_to_block(e);
        let mut args = b.block_params(e).to_vec();
        let m = args[mem];
        for &(at, v, t) in fixed {
            let c = b.ins().iconst(t, v);
            args.insert(at, c);
        }
        let call = b.ins().call(fr, &args);
        if let Some(&r) = b.inst_results(call).first() {
            let r = if b.func.dfg.value_type(r) == I32 {
                b.ins().uextend(I64, r)
            } else {
                r
            };
            b.ins()
                .store(MemFlagsData::trusted(), r, m, MEM_COLD_RET as i32);
        }
        b.ins().return_(&[]);
        b.seal_all_blocks();
        b.finalize(module.target_config());
    }
    let id = module
        .declare_function(name, Linkage::Local, &ctx.func.signature)
        .map_err(|e| e.to_string())?;
    module
        .define_function(id, &mut ctx)
        .map_err(|e| e.to_string())?;
    let size = ctx
        .compiled_code()
        .ok_or("no compiled code")?
        .code_info()
        .total_size;
    listed.push((name.to_string(), id, size as usize, Vec::new()));
    Ok(id)
}

impl Drop for Jit {
    fn drop(&mut self) {
        // `YAVS_CLIFT_BLOCKCOV`: the module's data goes with it.
        if !self.cov_at.is_empty() {
            crate::blockcov::freeze(&self.cov_at);
        }
    }
}

impl Jit {
    pub fn new() -> Result<Jit, Error> {
        // The JIT module appends to `/tmp/perf-<pid>.map` whenever `PERF_BUILDID_DIR` is set (`perf
        // stat` and `perf record` both set it), panics when that fails and never removes the file
        // (#1170). Only `YAVS_CLIFT_PERFMAP=1` asks for the map, which our own writer makes.
        static HIDE: std::sync::Once = std::sync::Once::new();
        HIDE.call_once(|| {
            // SAFETY: runs once, before the JIT module reads the variable; nothing here reads it.
            unsafe { std::env::remove_var("PERF_BUILDID_DIR") };
        });
        if flag("YAVS_CLIFT_PERFMAP", "0") == "1" {
            yavs_rt::perfmap::start();
        }
        let opt = flag("YAVS_CLIFT_OPT", "speed");
        let verify = flag(
            "YAVS_CLIFT_VERIFY",
            if cfg!(debug_assertions) { "1" } else { "0" },
        );
        let ra = flag("YAVS_CLIFT_RA", "backtracking");
        let native_on = flag("YAVS_CLIFT_NATIVE", "1") != "0";
        let native_limit = flag("YAVS_CLIFT_NATIVE_MAX", "")
            .parse()
            .unwrap_or(usize::MAX);
        let inline_max = flag("YAVS_CLIFT_INLINE", "150").parse().unwrap_or(0);
        let pin = flag("YAVS_CLIFT_PIN", "1") != "0";
        let flags = [
            ("opt_level", opt.as_str()),
            (
                "enable_verifier",
                if verify == "1" { "true" } else { "false" },
            ),
            ("regalloc_algorithm", ra.as_str()),
            ("enable_pinned_reg", if pin { "true" } else { "false" }),
        ];
        let mut b = JITBuilder::with_flags(&flags, cranelift_module::default_libcall_names())
            .map_err(|e| e.to_string())?;
        // The id symbol of a copy of a subprogram (`Jit::slot`): its address is the id.
        b.symbol_lookup_fn(Box::new(|name| {
            let id: usize = name.strip_prefix(SLOT)?.rsplit('.').next()?.parse().ok()?;
            Some(std::ptr::without_provenance(id))
        }));
        for (n, p) in [
            (STEP, yavs_rt_step as *const u8),
            (HOST, yavs_rt_host as *const u8),
            (SIGNAL, yavs_rt_signal as *const u8),
            (LCOPY, yavs_rt_lcopy as *const u8),
            (DEOPT, clift_deopt as *const u8),
            (DEOPT_SLOTS, yavs_rt_deopt_slots as *const u8),
            (DEOPT_END, yavs_rt_deopt_end as *const u8),
            ("clift_zero", clift_zero as *const u8),
            ("clift_move", clift_move as *const u8),
            ("clift_fill", clift_fill as *const u8),
            ("clift_lfill", clift_lfill as *const u8),
            (MEMEQ, yavs_rt_memeq as *const u8),
            (ARRCMP, yavs_rt_arrcmp as *const u8),
            (ARITH, yavs_rt_arith as *const u8),
            (CAT, yavs_rt_cat as *const u8),
            (LAYOUT_INTO, yavs_rt_layout_into as *const u8),
            (FREE, yavs_rt_free as *const u8),
            (NEW, yavs_rt_new as *const u8),
            (WAIT, yavs_rt_wait as *const u8),
            (WAIT_ON, yavs_rt_wait_on as *const u8),
            (WAIT_SAME, yavs_rt_wait_same as *const u8),
            (DRIVE, yavs_rt_drive as *const u8),
            (DRIVE_BIT, yavs_rt_drive_bit as *const u8),
            (DRIVE_F, yavs_rt_drive_f as *const u8),
            (SCATTER, yavs_rt_scatter as *const u8),
            (SCATTER_CMP, yavs_rt_scatter_cmp as *const u8),
            (SCATTER_PART, yavs_rt_scatter_part as *const u8),
            (GATHER, yavs_rt_gather as *const u8),
            (DRIVE_SRC, yavs_rt_drive_src as *const u8),
            (GATE_CHECK, yavs_rt_gate_check as *const u8),
            (IMAGE_CHECK, yavs_rt_image_check as *const u8),
            (ELOOP_EXEC, yavs_rt_eloop_exec as *const u8),
            (CODES, yavs_rt_codes as *const u8),
            (PLANES, yavs_rt_planes as *const u8),
            (NATIVE, yavs_rt_native as *const u8),
            (FAST, yavs_rt_fast as *const u8),
            (TROOT, yavs_rt_troot as *const u8),
            (ENDSTMT, yavs_rt_endstmt as *const u8),
            (XSTEP, yavs_rt_xstep as *const u8),
            (MEMO, yavs_rt_memo as *const u8),
            (MEMO_KEEP, yavs_rt_memo_keep as *const u8),
            (DRIVE_NAT, yavs_rt_drive_nat as *const u8),
            (ELOOP, yavs_rt_eloop as *const u8),
            (LAYOUT_WORD, yavs_rt_layout_word as *const u8),
            (DRIVE_FLUSH, yavs_rt_drive_flush as *const u8),
            (REGION, yavs_rt_region as *const u8),
            (HOLD_CHECK, yavs_rt_hold_check as *const u8),
            (LAYOUT_CHECK, yavs_rt_layout_check as *const u8),
            (MEMO_HOLDS, yavs_rt_memo_holds as *const u8),
            (RARE, yavs_rt_rare as *const u8),
            (STEPS, yavs_rt_steps as *const u8),
            (WAIT_EDGE, yavs_rt_wait_edge as *const u8),
            (WAIT_AT, yavs_rt_wait_at as *const u8),
            (TIMED_OUT, yavs_rt_timed_out as *const u8),
            (SCAN, yavs_rt_scan as *const u8),
        ] {
            b.symbol(n, p);
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(p) = crate::hugearena::provider() {
            b.memory_provider(p);
        }
        let near = arena_near();
        NEAR_CALLS.store(near, Ordering::Relaxed);
        let mut module = JITModule::new(b);
        let mut callbacks = HashSet::new();
        let mut imp = |name: &str, params: &[Type], ret: Option<Type>| {
            let mut s = module.make_signature();
            s.params.extend(params.iter().map(|&t| AbiParam::new(t)));
            s.returns.extend(ret.map(AbiParam::new));
            let id = module
                .declare_function(name, Linkage::Import, &s)
                .map_err(|e| e.to_string())?;
            callbacks.insert(id.as_u32());
            Ok::<_, String>(id)
        };
        let step = imp(STEP, &[I64, I64, I64, I32], Some(I32))?;
        let host = imp(HOST, &[I64, I64, I64, I64, I64, I32], Some(I64))?;
        let signal = imp(SIGNAL, &[I64, I64, I64, I32, I32], Some(I32))?;
        let lcopy = imp(LCOPY, &[I64; 7], None)?;
        let zero = imp("clift_zero", &[I64, I64], None)?;
        let mov = imp("clift_move", &[I64, I64, I64], None)?;
        let fill = imp("clift_fill", &[I64, I64, I64, I64], None)?;
        let lfill = imp("clift_lfill", &[I64, I64, I64, I64], None)?;
        let memeq = imp(MEMEQ, &[I64, I64, I64], Some(I64))?;
        let arrcmp = imp(ARRCMP, &[I64; 5], Some(I64))?;
        let arith = imp(ARITH, &[I64; 4], Some(I64))?;
        let cat = imp(
            CAT,
            &[I64, I64, I64, I64, I64, I64, I32, I32, I32],
            Some(I32),
        )?;
        let layout_into = imp(LAYOUT_INTO, &[I64, I64, I32, I64, I64, I64], Some(I64))?;
        let free = imp(FREE, &[I64, I64, I64, I64], Some(I32))?;
        let new = imp(NEW, &[I64, I64, I64, I64, I64, I64, I64], Some(I64))?;
        let deopt = imp(
            DEOPT,
            &[I64, I64, I32, I32, I64, I64, I64, I64, I64],
            Some(I64),
        )?;
        let deopt_slots = imp(DEOPT_SLOTS, &[I64], Some(I64))?;
        let deopt_end = imp(DEOPT_END, &[I64, I64, I32], Some(I32))?;
        let wait_sig = [I64, I64, I64, I32, I64, I64];
        let kernel = [
            imp(WAIT, &wait_sig, Some(I32))?,
            imp(WAIT_ON, &wait_sig, Some(I32))?,
            imp(WAIT_SAME, &wait_sig, Some(I32))?,
            imp(
                DRIVE,
                &[I64, I64, I64, I32, I32, I64, I64, I64, I32],
                Some(I32),
            )?,
            imp(
                DRIVE_BIT,
                &[I64, I64, I64, I32, I32, I64, I64, I64, I64],
                Some(I32),
            )?,
            imp(CODES, &[I64; 4], None)?,
            imp(PLANES, &[I64; 5], None)?,
            imp(NATIVE, &[I64, I64, I32, I64, I32, I64, I64], Some(I32))?,
            imp(FAST, &[I64, I64, I64, I32, I32, I64, I64], Some(I32))?,
            imp(TROOT, &[I64, I64, I64, I32, I64, I64], Some(I32))?,
            imp(ENDSTMT, &[I64, I64, I64], None)?,
            imp(
                XSTEP,
                &[I64, I64, I32, I32, I64, I64, I64, I32, I64, I64, I32, I64],
                Some(I32),
            )?,
            imp(MEMO, &[I64, I64, I32, I64, I32, I64, I64], Some(I32))?,
            imp(MEMO_KEEP, &[I64, I64, I32, I64, I32, I64, I64], Some(I32))?,
            imp(DRIVE_NAT, &[I64, I64, I32, I64, I64, I64, I32], Some(I32))?,
            imp(ELOOP, &[I64; 12], Some(I64))?,
            imp(LAYOUT_WORD, &[I64, I32, I64, I64, I32], Some(I64))?,
            imp(DRIVE_FLUSH, &[I64, I64, I64, I32], Some(I32))?,
            imp(REGION, &[I64, I64, I64, I64, I32, I64], None)?,
            imp(WAIT_EDGE, &[I64, I64, I64, I64, I32], Some(I32))?,
            imp(SCAN, &[I64; 11], Some(I32))?,
            imp(DRIVE_F, &[I64, I32, I32, I64, I64, I64], Some(I32))?,
            imp(
                GATE_CHECK,
                &[I64, I32, I32, I64, I64, I64, I64, I64, I32],
                None,
            )?,
            imp(IMAGE_CHECK, &[I64, I32, I32], None)?,
            imp(ELOOP_EXEC, &[I64; 8], Some(I64))?,
            imp(SCATTER, &[I64, I32, I32, I64, I64, I64], Some(I32))?,
            imp(GATHER, &[I64, I32, I64, I64, I64], Some(I32))?,
            imp(DRIVE_SRC, &[I64, I32, I64, I64, I64, I64], Some(I32))?,
            imp(SCATTER_CMP, &[I64, I32, I32, I64, I64, I64], Some(I32))?,
            imp(
                SCATTER_PART,
                &[I64, I32, I32, I64, I64, I64, I64, I64],
                Some(I32),
            )?,
            imp(WAIT_AT, &wait_sig, Some(I32))?,
            imp(TIMED_OUT, &[I64], Some(I32))?,
        ];
        let hold_check = imp(HOLD_CHECK, &[I64, I64, I64, I64, I64, I32, I64, I64], None)?;
        let layout_check = imp(LAYOUT_CHECK, &[I64, I32, I64, I64, I32, I64], None)?;
        let memo_holds = imp(MEMO_HOLDS, &[I64, I64, I32, I64, I32, I64, I64], None)?;
        let rare = imp(RARE, &[I32], None)?;
        let steps = imp(STEPS, &[I64, I64, I64, I32, I32], Some(I32))?;
        let mut stubs = Vec::new();
        let cold_host = cold_stub(
            &mut module,
            "cold_host",
            host,
            &[I64, I64, I64, I64, I64, I32],
            1,
            &[],
            &mut stubs,
        )?;
        // `(env, regs, mem, dst, h)`, as `yavs_rt_fast(env, regs, mem, FAST_DEREF, dst, h, 0)`.
        let cold_deref = cold_stub(
            &mut module,
            "cold_deref",
            kernel[8],
            &[I64, I64, I64, I32, I64],
            2,
            &[(3, FAST_DEREF as i64, I32), (6, 0, I64)],
            &mut stubs,
        )?;
        let cold_region = cold_stub(
            &mut module,
            "cold_region",
            kernel[18],
            &[I64, I64, I64, I64, I32, I64],
            1,
            &[],
            &mut stubs,
        )?;
        let mut sig = module.make_signature();
        sig.params.extend([AbiParam::new(I64); 3]);
        sig.params.push(AbiParam::new(I32));
        sig.returns.push(AbiParam::new(I32));
        let pre_target = crate::cache::pre_target(
            module.isa(),
            &format!(
                "{:?} {:?} {:?} near {near}",
                inlcmp_mode(),
                image_mode(),
                image_inline()
            ),
        );
        Ok(Jit {
            module,
            step,
            host,
            signal,
            lcopy,
            zero,
            mov,
            fill,
            lfill,
            memeq,
            arrcmp,
            arith,
            cat,
            layout_into,
            free,
            new,
            deopt,
            deopt_slots,
            deopt_end,
            kernel,
            cold_host,
            cold_deref,
            cold_region,
            hold_check,
            layout_check,
            memo_holds,
            rare,
            steps,
            tables: HashMap::new(),
            table_names: HashMap::new(),
            sig,
            native_on,
            native_limit,
            inline_max,
            pin,
            natives: HashMap::new(),
            building: HashSet::new(),
            nmemo: NativeMemo::default(),
            via_ntab: flag("YAVS_CLIFT_NTAB", "0") == "1",
            perfmap: (flag("YAVS_CLIFT_PERFMAP", "0") == "1").then_some(stubs),
            callbacks,
            near,
            allowed: None,
            routes: Default::default(),
            frames: HashMap::new(),
            cached_only: false,
            missed: false,
            missed_clif: None,
            bodies: HashMap::new(),
            pre_target,
            sub_now: None,
            slots: HashMap::new(),
            slot_tags: HashMap::new(),
            last_cov: None,
            cov_n: 0,
            covs: Vec::new(),
            cov_at: Vec::new(),
        })
    }

    /// Translate and define `f` as `f<id>`; call `finalize` before running it.
    pub fn define(
        &mut self,
        prog: &Program,
        id: FuncId,
        f: &Func,
    ) -> Result<(ClifId, Vec<String>), Error> {
        if let Some(r) = bad_reg(f) {
            return Err(format!("register r{} beyond the frame", r.0));
        }
        if let Some(&c) = self.frames.get(&id) {
            return Ok((c, Vec::new()));
        }
        if std::env::var_os("YAVS_CLIFT_DUMP").is_some() {
            eprintln!("{}", prog.dump_func(id));
        }
        let b = self.build(prog, id, f, false)?;
        self.frames.insert(id, b.fid);
        Ok((b.fid, b.stepped))
    }

    /// `Generator::cached_only`: from now on compile nothing the compilation cache does not have.
    pub fn set_cached_only(&mut self, on: bool) {
        self.cached_only = on;
        self.missed = false;
    }

    /// Whether a function was not compiled because the cache did not have it (`set_cached_only`).
    pub fn missed(&self) -> bool {
        self.missed
    }

    /// The symbol `fid` was declared under (`yavs_rt::perfmap::symbol`).
    fn symbol_of(&self, fid: ClifId) -> String {
        let d = self.module.declarations().get_function_decl(fid);
        d.linkage_name(fid).into_owned()
    }

    /// Compile `ctx` into `fid` (`define_code_in`) and list it for the perf map, whether the code
    /// was compiled or linked from the compilation cache; Cranelift's key of the body when there
    /// is a cache.
    fn define_code(&mut self, fid: ClifId, ctx: &mut Context) -> Result<Option<[u8; 32]>, String> {
        let key = self.define_code_in(fid, ctx)?;
        if self.perfmap.is_none() {
            return Ok(key);
        }
        let c = ctx.compiled_code().ok_or("no compiled code")?;
        // IR pc of each stretch of machine code (`YAVS_CLIFT_CODEDIR`: `<name>.srcmap`).
        let map = if srcmap() {
            c.buffer
                .get_srclocs_sorted()
                .iter()
                .map(|m| {
                    let at = if m.loc.is_rel() {
                        m.loc.relocate(ctx.func.params.base_srcloc())
                    } else {
                        m.loc.as_abs()
                    };
                    (m.start, m.end, if at.is_default() { 0 } else { at.bits() })
                })
                .collect()
        } else {
            Vec::new()
        };
        let size = c.code_info().total_size as usize;
        let name = self.symbol_of(fid);
        if let Some(list) = self.perfmap.as_mut() {
            list.push((name, fid, size, map));
        }
        Ok(key)
    }

    /// Compile `ctx` into `fid`: linked from the compilation cache when it has the function
    /// (`cache.rs`), else compiled, and stored when there is a cache.
    fn define_code_in(
        &mut self,
        fid: ClifId,
        ctx: &mut Context,
    ) -> Result<Option<[u8; 32]>, String> {
        let Some(store) = crate::cache::store() else {
            return self
                .module
                .define_function(fid, ctx)
                .map(|_| None)
                .map_err(|e| format!("{e:?}"));
        };
        let mut kv = crate::cache::Kv::new(store);
        let isa = self.module.isa();
        if self.cached_only {
            let clif = crate::cache::clif_key(isa, &ctx.func);
            if !crate::cache::has_code(&clif) {
                self.missed = true;
                self.missed_clif = Some(clif);
                return Err(NOT_CACHED.into());
            }
        }
        let hit = ctx
            .compile_with_cache(isa, &mut kv, &mut Default::default())
            .map_err(|e| format!("{:?}", e.inner))?
            .1;
        if hit {
            crate::cache::note_hit();
        } else if let Some((id, tag)) = self.sub_now {
            crate::cache::note_sub(2, id, tag);
        }
        let code = ctx.compiled_code().ok_or("no compiled code")?;
        self.define_compiled(fid, &ctx.func, code)?;
        Ok(kv.asked())
    }

    /// Define `fid` as `code`, whose references are named by `func`'s parameters.
    fn define_compiled(
        &mut self,
        fid: ClifId,
        func: &ir::Function,
        code: &CompiledCode,
    ) -> Result<(), String> {
        let relocs: Vec<ModuleReloc> = code
            .buffer
            .relocs()
            .iter()
            .map(|r| ModuleReloc::from_mach_reloc(r, func, fid))
            .collect();
        let align = u64::from(code.buffer.min_alignment);
        self.module
            .define_function_bytes(fid, align, code.code_buffer(), &relocs)
            .map_err(|e| format!("{e:?}"))
    }

    /// Make the native-frame variant of `id` if it can have one; whether it has one.
    pub fn make_native(&mut self, prog: &Program, id: FuncId) -> bool {
        matches!(
            self.native_of(prog, id, false),
            NatVar::Direct(_) | NatVar::Indirect
        )
    }

    /// Compile only these functions' variants as dependencies from now on (`Generator::tree`).
    pub fn allow(&mut self, ids: &[FuncId]) {
        self.allowed = Some(ids.iter().copied().collect());
    }

    /// The native-frame variant of `id`, made on first use.
    fn native_of(&mut self, prog: &Program, id: FuncId, forced: bool) -> NatVar {
        if !self.native_on {
            return NatVar::No;
        }
        if let Some(r) = self.natives.get(&id) {
            return r.clone().map_or(NatVar::No, NatVar::Direct);
        }
        if !forced && self.allowed.as_ref().is_some_and(|a| !a.contains(&id)) {
            return NatVar::Indirect;
        }
        // A function calling itself, directly or not, calls through `Mem::ntab`.
        if !self.building.insert(id) {
            return NatVar::Indirect;
        }
        let r = self.try_native(prog, id);
        self.building.remove(&id);
        // (A probe of the cache that missed decides nothing: a compile later makes the variant.)
        if r.is_none() && self.missed {
            return NatVar::No;
        }
        self.natives.insert(id, r.clone());
        r.map_or(NatVar::No, NatVar::Direct)
    }

    fn try_native(&mut self, prog: &Program, id: FuncId) -> Option<Rc<NatInfo>> {
        let f = prog.func(id)?;
        let dump = std::env::var_os("YAVS_CLIFT_DUMP").is_some();
        // The functions that run on native frames are the LLVM tier's rule (`native_set`).
        if f.code.is_empty() || !self.nmemo.is(prog, id) {
            if dump {
                eprintln!(
                    "no native variant of {id} {}: not in the native set",
                    f.name
                );
            }
            return None;
        }
        if self.natives.values().flatten().count() >= self.native_limit {
            return None;
        }
        let built = match self.build(prog, id, f, true) {
            Ok(r) => r,
            Err(why) => {
                if dump {
                    eprintln!("no native variant of {id} {}: {why}", f.name);
                }
                return None;
            }
        };
        let cid = built.fid;
        let call = if f.parent.is_none() {
            match self.define_adapter(f, cid) {
                Ok(c) => Some(c),
                Err(why) => {
                    if dump {
                        eprintln!("no adapter of {id} {}: {why}", f.name);
                    }
                    return None;
                }
            }
        } else {
            None
        };
        if dump {
            eprintln!(
                "native variant #{} of {} {}",
                self.natives.values().flatten().count() + 1,
                id,
                f.name
            );
            // The IR the variant was lowered from: a native-only body has no frame dump.
            eprint!("{}", prog.dump_func(id));
        }
        Some(Rc::new(NatInfo {
            id: cid,
            call,
            body: RefCell::new(built.body),
            nats: built.nats,
            pre: built.pre,
        }))
    }

    /// `c<id>(env, mem, depth, cells) -> i64` (`CallFn`): the variant `nat` with its argument cells
    /// read from an array, for the interpreter's calls (`Tier::call`).
    fn define_adapter(&mut self, f: &Func, nat: ClifId) -> Result<ClifId, Error> {
        let mut ctx = self.module.make_context();
        let mut fctx = FunctionBuilderContext::new();
        ctx.func.signature.params.extend([AbiParam::new(I64); 4]);
        ctx.func.signature.returns.push(AbiParam::new(I64));
        ctx.func.signature.call_conv = self.sig.call_conv;
        let fr = self.module.declare_func_in_func(nat, &mut ctx.func);
        let ncells: usize = f
            .params
            .iter()
            .map(|p| 1 + usize::from(p.width == Width::Sig))
            .sum();
        {
            let mut b = FunctionBuilder::new(&mut ctx.func, &mut fctx);
            let e = b.create_block();
            b.append_block_params_for_function_params(e);
            b.switch_to_block(e);
            let p = b.block_params(e).to_vec();
            let mut args = vec![p[0], p[1], p[2]];
            for k in 0..ncells {
                let v = b
                    .ins()
                    .load(I64, MemFlagsData::trusted(), p[3], (8 * k) as i32);
                args.push(v);
            }
            let call = b.ins().call(fr, &args);
            let r = b.inst_results(call)[0];
            b.ins().return_(&[r]);
            b.seal_all_blocks();
            b.finalize(self.module.target_config());
        }
        let fid = self
            .module
            .declare_function(
                &format!("c{}", &self.symbol_of(nat)[1..]),
                Linkage::Export,
                &ctx.func.signature,
            )
            .map_err(|e| e.to_string())?;
        if self.pin {
            pin_mem(&mut ctx.func, 1, false);
        }
        crate::cold::propagate(&mut ctx.func);
        if let Err(e) = self.define_code(fid, &mut ctx) {
            if e == NOT_CACHED {
                return Err(e);
            }
            if cfg!(debug_assertions) {
                panic!(
                    "Cranelift rejected the adapter of f{}: {e:?}\n{}",
                    nat.as_u32(),
                    ctx.func.display()
                );
            }
            return Err(format!("Cranelift: {e} (a bug in yavs)"));
        }
        self.module.clear_context(&mut ctx);
        Ok(fid)
    }

    /// The native-frame code and `CallFn` adapter of each variant made so far (0: none), after
    /// `finalize`.
    pub fn variants(&self) -> Vec<(FuncId, usize, usize)> {
        let mut v: Vec<_> = self
            .natives
            .iter()
            .filter_map(|(&id, n)| n.as_ref().map(|n| (id, n)))
            .map(|(id, n)| {
                let at = |c: ClifId| self.module.get_finalized_function(c) as usize;
                (id, at(n.id), n.call.map_or(0, at))
            })
            .collect();
        v.sort_by_key(|x| x.0.0);
        v
    }

    /// Translate `f` into a function defined in the module: the frame-mode `f<id>`, or (`native`)
    /// the native-frame variant `n<id>`, whose Cranelift body is returned when it was made. The
    /// compilation cache is asked by the pre-key before anything is lowered (`cache::pre_key`).
    fn build(
        &mut self,
        prog: &Program,
        id: FuncId,
        f: &Func,
        native: bool,
    ) -> Result<Built, Error> {
        // The callees that run on native frames (the LLVM tier's rule): called directly when
        // they have a variant in this module, else through `Mem::ntab`. A native variant is made
        // only when every such callee can be called. (A native variant's callees are all in
        // `native_set`, the frame-mode code's are where they are in their own.)
        let tag = prog.copy_tag(id).unwrap_or(u64::from(id.0));
        let route = self
            .allowed
            .is_some()
            .then(|| self.routes.get(prog, tag, native))
            .flatten();
        let mut nats: HashMap<FuncId, Option<Rc<NatInfo>>> = HashMap::new();
        for i in &f.code {
            let (Inst::Call { func, args, .. } | Inst::CallProt { func, args, .. }) = *i else {
                continue;
            };
            let prot = matches!(i, Inst::CallProt { .. });
            let Some(g) = prog.func(func) else { continue };
            // (A copy's frame stands for its process's: what is nested in the process is nested in it.)
            if nats.contains_key(&func)
                || !self.nmemo.is(prog, func)
                || !call_fits(f, prog.base_of(id), g, args, prot)
            {
                continue;
            }
            if self.via_ntab {
                nats.insert(func, None);
                continue;
            }
            let stored = route
                .as_ref()
                .and_then(|r| r.get(&prog.code_key(func)).copied());
            if stored == Some(false) {
                nats.insert(func, None);
                continue;
            }
            match self.native_of(prog, func, stored == Some(true)) {
                NatVar::Direct(n) => nats.insert(func, Some(n)),
                NatVar::Indirect => nats.insert(func, None),
                NatVar::No if native => return Err(format!("{func} has no native variant")),
                NatVar::No => None,
            };
        }
        let route_now: Vec<(u64, bool)> = nats
            .iter()
            .map(|(&g, n)| (prog.code_key(g), n.is_some()))
            .collect();
        let fresh_route = self.allowed.is_some() && route.is_none();
        let mut route_of: Vec<(FuncId, bool)> =
            nats.iter().map(|(&g, n)| (g, n.is_some())).collect();
        route_of.sort_unstable_by_key(|r| r.0.0);
        let pre = self.pre_key(prog, id, f, native, &nats);
        let stored = pre.as_ref().and_then(crate::cache::pre_get);
        let check = crate::cache::check();
        let linked = |jit: &mut Jit, stored: &Option<Pre>| -> Result<Option<Built>, Error> {
            let Some(Pre::Code {
                clif,
                names,
                stepped,
            }) = stored
            else {
                return Ok(None);
            };
            let Some(fid) = jit.link(prog, id, f, native, clif, names)? else {
                return Ok(None);
            };
            if fresh_route {
                jit.routes.add(tag, native, route_now.iter().copied());
            }
            if prog.is_sub_copy(id) {
                crate::cache::note_sub(0, id.0, tag);
            }
            Ok(Some(Built {
                fid,
                stepped: crate::cache::stepped_list(stepped),
                body: None,
                nats: route_of.clone(),
                pre,
            }))
        };
        if !check {
            if let Some(Pre::Refused(why)) = &stored {
                return Err(why.clone());
            }
            if let Some(b) = linked(self, &stored)? {
                return Ok(b);
            }
            // The entry names code the store does not have: a probe needs no body to say so. (The
            // store is asked again every time, so code compiled since is found.)
            if self.cached_only
                && let Some(Pre::Code { clif, .. }) = &stored
                && !crate::cache::has_code(clif)
            {
                self.missed = true;
                return Err(NOT_CACHED.into());
            }
        }
        crate::cache::note_lowered(id.0, native);
        self.last_cov = None;
        let (mut ctx, stepped) = match self.lower(prog, id, f, native, &nats) {
            Ok(r) => r,
            Err(why) => {
                if let Some(k) = &pre {
                    let now = Pre::Refused(why.clone());
                    crate::cache::pre_note(k, stored.as_ref(), &now, &f.name, id.0, native);
                }
                return Err(why);
            }
        };
        let cov = self.last_cov.take();
        let body = native.then(|| Rc::new(ctx.func.clone()));
        crate::cold::propagate(&mut ctx.func);
        // The instances of a process with equal code (`Program::copy_of` of data the code does not
        // read) are one function, as the LLVM tier's twins.
        let copy = !native && prog.base_of(id) != id;
        // A function with a pre-key and no copy gets its Cranelift key from the compile, which
        // hashes the body anyway (`define_code_in`).
        let clif = (copy || (check && pre.is_some()))
            .then(|| crate::cache::clif_key(self.module.isa(), &ctx.func));
        let mut now = pre.as_ref().zip(clif).map(|(k, clif)| {
            let now = self.pre_code(clif, &ctx.func, &stepped);
            crate::cache::pre_check(k, stored.as_ref(), &now, &f.name, id.0, native);
            (k, now)
        });
        // (The check made sure the entry is this code: go on as a run without the check does.)
        if check && let Some(b) = linked(self, &stored)? {
            return Ok(Built { body, ..b });
        }
        let sub = prog.is_sub_copy(id).then_some((id.0, tag));
        if let Some((id, tag)) = sub {
            crate::cache::note_sub(1, id, tag);
        }
        // (With `YAVS_CLIFT_BLOCKCOV` the copies' own tables are not part of the key.)
        let shared = clif
            .filter(|_| copy)
            .map(|c| body_key(&c, &ctx.func, cov.as_ref().map(|c| c.0.as_u32())));
        if let Some(&c) = shared.as_ref().and_then(|k| self.bodies.get(k)) {
            // Counts as linked from the cache, so `--tier=auto` charges a link (the LLVM tier's
            // twins do the same).
            crate::cache::note_hit();
            self.module.clear_context(&mut ctx);
            if let Some((k, now)) = &now {
                crate::cache::pre_note(k, stored.as_ref(), now, &f.name, id.0, native);
            }
            if fresh_route {
                self.routes.add(tag, native, route_now.iter().copied());
            }
            return Ok(Built {
                fid: c,
                stepped,
                body: None,
                nats: route_of,
                pre,
            });
        }
        let fid = self
            .module
            .declare_function(
                &symbol(prog, if native { "n" } else { "f" }, id),
                Linkage::Export,
                &ctx.func.signature,
            )
            .map_err(|e| e.to_string())?;
        if let Some((did, blocks)) = cov {
            let name = self.symbol_of(fid);
            let key = crate::blockcov::key(prog, id, native);
            self.covs.push((name, key, did, blocks));
        }
        // `YAVS_CLIFT_ASM=<function id>`: the machine code of that function (variant) on stderr.
        let asm = std::env::var("YAVS_CLIFT_ASM")
            .is_ok_and(|v| v.parse::<u32>().is_ok_and(|n| n == id.0));
        ctx.set_disasm(asm);
        // The names before the compile, which rewrites the body; the key comes with the compile.
        let late = (now.is_none() && pre.is_some()).then(|| {
            (
                self.names_of(&ctx.func),
                crate::cache::stepped_counts(&stepped),
                cfg!(debug_assertions)
                    .then(|| crate::cache::clif_key(self.module.isa(), &ctx.func)),
            )
        });
        self.sub_now = sub;
        let defined = self.define_code(fid, &mut ctx);
        self.sub_now = None;
        let hashed = match defined {
            Ok(k) => k,
            Err(e) => {
                if e == NOT_CACHED {
                    // The pre-key's entry names the code even so: the next probe skips the body.
                    let missed = self.missed_clif.take();
                    let now = now.or_else(|| {
                        let (k, (names, stepped, _), clif) = (pre.as_ref()?, late?, missed?);
                        Some((
                            k,
                            Pre::Code {
                                clif,
                                names,
                                stepped,
                            },
                        ))
                    });
                    if let Some((k, now)) = &now {
                        crate::cache::pre_note(k, stored.as_ref(), now, &f.name, id.0, native);
                    }
                    return Err(e);
                }
                // A Cranelift error (the verifier is on in debug builds) is a bug of the lowering:
                // debug builds stop with the function, release builds leave it interpreted.
                if cfg!(debug_assertions) {
                    panic!(
                        "Cranelift rejected f{}{}: {e:?}\n{}",
                        id.0,
                        if native {
                            " (native-frame variant)"
                        } else {
                            ""
                        },
                        ctx.func.display()
                    );
                }
                return Err(format!("Cranelift: {e} (a bug in yavs)"));
            }
        };
        if let (Some(k), Some((names, stepped, want)), Some(clif)) = (&pre, late, hashed) {
            debug_assert!(
                want.is_none_or(|w| w == clif),
                "the key the compile hashed is not the body's"
            );
            crate::cache::note_key_reused();
            now = Some((
                k,
                Pre::Code {
                    clif,
                    names,
                    stepped,
                },
            ));
        }
        if let Some((k, now)) = &now {
            crate::cache::pre_note(k, stored.as_ref(), now, &f.name, id.0, native);
        }
        if fresh_route {
            self.routes.add(tag, native, route_now.iter().copied());
        }
        if let Some(v) = ctx
            .compiled_code()
            .and_then(|c| c.vcode.as_ref())
            .filter(|_| asm)
        {
            eprintln!(
                "asm of {} f{}:\n{v}",
                if native { "variant" } else { "frame code" },
                id.0
            );
        }
        self.module.clear_context(&mut ctx);
        if let Some(k) = shared {
            self.bodies.insert(k, fid);
        }
        Ok(Built {
            fid,
            stepped,
            body,
            nats: route_of,
            pre,
        })
    }

    /// The pre-key of a function about to be made with the callees `nats`; none in a run without
    /// pre-keys, for a program not cached and when a direct callee has none.
    fn pre_key(
        &self,
        prog: &Program,
        id: FuncId,
        f: &Func,
        native: bool,
        nats: &HashMap<FuncId, Option<Rc<NatInfo>>>,
    ) -> Option<yavs_cache::Key> {
        let (target, switches) = self.pre_target.as_ref()?;
        let identity = prog.identity.as_deref()?;
        crate::cache::store()?;
        if f.code.is_empty() || BREAK.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        let mut callees = Vec::with_capacity(nats.len());
        for (g, n) in nats {
            callees.push((
                prog.code_key(*g),
                match n {
                    Some(n) => Some(n.pre?),
                    None => None,
                },
            ));
        }
        callees.sort_unstable_by_key(|c| c.0);
        let func = prog.code_key_bytes(f)?;
        let mut facts = HashBytes(Vec::new());
        prog.facts(id).hash(&mut facts);
        if !prog.named_before {
            crate::cache::note_pre_unstored();
        }
        Some(crate::cache::pre_key(&PreInputs {
            fingerprint: &yavs_ir::opt::fingerprint(),
            target,
            switches,
            identity,
            base: prog.code_key(id),
            native,
            func: &func,
            facts: &facts.0,
            callees: &callees,
        }))
    }

    /// The pre-key entry of the code `func` compiled to (Cranelift key `clif`).
    fn pre_code(&self, clif: [u8; 32], func: &ir::Function, stepped: &[String]) -> Pre {
        Pre::Code {
            clif,
            names: self.names_of(func),
            stepped: crate::cache::stepped_counts(stepped),
        }
    }

    /// The symbols `func` refers to, as any run names them, in the order of its references.
    fn names_of(&self, func: &ir::Function) -> Vec<Name> {
        let decls = self.module.declarations();
        func.params
            .user_named_funcs()
            .values()
            .map(|n| {
                if let (0, Some(&t)) = (n.namespace, self.slot_tags.get(&n.index)) {
                    Name::Slot(t)
                } else if n.namespace == 0 {
                    let c = ClifId::from_u32(n.index);
                    Name::Func(decls.get_function_decl(c).linkage_name(c).into_owned())
                } else {
                    self.table_names[&n.index].clone()
                }
            })
            .collect()
    }

    /// Define the code the entry of a pre-key names, with its symbols resolved in this module and
    /// nothing lowered; none when the code or a symbol is not there.
    fn link(
        &mut self,
        prog: &Program,
        id: FuncId,
        f: &Func,
        native: bool,
        clif: &[u8; 32],
        names: &[Name],
    ) -> Result<Option<ClifId>, Error> {
        let mut func = ir::Function::new();
        for (at, n) in names.iter().enumerate() {
            let (namespace, index) = match n {
                Name::Func(s) => match self.module.get_name(s) {
                    Some(FuncOrDataId::Func(c)) => (0, c.as_u32()),
                    _ => return Ok(None),
                },
                Name::Data { bytes, align8 } => (1, self.table(bytes, *align8)?.as_u32()),
                Name::Slot(tag) => {
                    let known = self.slots.get(tag).map(|s| s.0);
                    match known.or_else(|| prog.copy_with_tag(*tag)) {
                        Some(g) => (0, self.slot(prog, g)?.as_u32()),
                        None => return Ok(None),
                    }
                }
            };
            let r = func.declare_imported_user_function(ir::UserExternalName { namespace, index });
            // (The code names its symbols by this position.)
            if r.as_u32() as usize != at {
                return Ok(None);
            }
        }
        let shared = (!native && prog.base_of(id) != id).then(|| body_key(clif, &func, None));
        if let Some(&c) = shared.as_ref().and_then(|k| self.bodies.get(k)) {
            crate::cache::note_hit();
            return Ok(Some(c));
        }
        let Some(code) = crate::cache::stored_code(clif, &func) else {
            return Ok(None);
        };
        let signature = if native {
            native_sig(self.sig.call_conv, f)
        } else {
            self.sig.clone()
        };
        let name = symbol(prog, if native { "n" } else { "f" }, id);
        let fid = self
            .module
            .declare_function(&name, Linkage::Export, &signature)
            .map_err(|e| e.to_string())?;
        self.define_compiled(fid, &func, &code)?;
        crate::cache::note_hit();
        crate::cache::note_prehit(clif);
        if let Some(list) = self.perfmap.as_mut() {
            let size = code.code_info().total_size as usize;
            list.push((name, fid, size, Vec::new()));
        }
        if let Some(k) = shared {
            self.bodies.insert(k, fid);
        }
        Ok(Some(fid))
    }

    /// The id symbol of copy `g` of a subprogram in this module: an import whose address is the
    /// copy's id in this run, so code that names it is the same in every run (`Gen::fid`). A
    /// function reference, not data: Cranelift's inliner keeps a callee's function references.
    fn slot(&mut self, prog: &Program, g: FuncId) -> Result<ClifId, Error> {
        let tag = prog.copy_tag(g).ok_or("no copy")?;
        if let Some(&(h, c)) = self.slots.get(&tag) {
            return if h == g {
                Ok(c)
            } else {
                Err(format!("copies {h} and {g} have one tag"))
            };
        }
        let sig = Signature::new(self.sig.call_conv);
        let c = self
            .module
            .declare_function(&format!("{SLOT}{tag:016x}.{}", g.0), Linkage::Import, &sig)
            .map_err(|e| e.to_string())?;
        self.slots.insert(tag, (g, c));
        self.slot_tags.insert(c.as_u32(), tag);
        Ok(c)
    }

    /// The data `bytes` of the module (`align8`: 8-byte aligned), defined at the first use.
    fn table(&mut self, bytes: &[u8], align8: bool) -> Result<DataId, Error> {
        let key = (bytes.to_vec(), align8);
        if let Some(&d) = self.tables.get(&key) {
            return Ok(d);
        }
        let name = format!("t{}", self.tables.len());
        let d = self
            .module
            .declare_data(&name, Linkage::Local, false, false)
            .map_err(|e| e.to_string())?;
        let mut dd = DataDescription::new();
        dd.define(bytes.to_vec().into_boxed_slice());
        if align8 {
            dd.set_align(8);
        }
        self.module.define_data(d, &dd).map_err(|e| e.to_string())?;
        self.tables.insert(key, d);
        let name = Name::Data {
            bytes: bytes.to_vec(),
            align8,
        };
        self.table_names.insert(d.as_u32(), name);
        Ok(d)
    }

    /// The Cranelift body of a variant, for a caller that inlines: lowered now when the variant
    /// was linked from the cache, with the callees it was made with.
    fn body_of(
        &mut self,
        prog: &Program,
        g: FuncId,
        n: &NatInfo,
    ) -> Result<Rc<ir::Function>, Error> {
        if let Some(b) = n.body.borrow().as_ref() {
            return Ok(b.clone());
        }
        let f = prog.func(g).ok_or("no such function")?;
        let nats = n
            .nats
            .iter()
            .map(|&(h, direct)| {
                let v = if direct {
                    self.natives.get(&h).cloned().flatten()
                } else {
                    None
                };
                (h, v)
            })
            .collect();
        crate::cache::note_lowered(g.0, true);
        let (ctx, _) = self.lower(prog, g, f, true, &nats)?;
        let b = Rc::new(ctx.func.clone());
        *n.body.borrow_mut() = Some(b.clone());
        Ok(b)
    }

    /// The Cranelift function of `f` (the frame-mode code or, `native`, the variant) with the
    /// callees `nats`, the small ones inlined, and the kinds of instruction it steps.
    fn lower(
        &mut self,
        prog: &Program,
        id: FuncId,
        f: &Func,
        native: bool,
        nats: &HashMap<FuncId, Option<Rc<NatInfo>>>,
    ) -> Result<(Context, Vec<String>), Error> {
        let mut ctx = self.module.make_context();
        let mut fctx = FunctionBuilderContext::new();
        let cheap = crate::blockcov::cheap(&crate::blockcov::key(prog, id, native)).filter(|_| {
            !native || std::env::var_os("YAVS_CLIFT_CHEAP_NATIVE").is_none_or(|v| v != "0")
        });
        // Data for the table natives this function uses.
        let mut tabs = HashMap::new();
        for i in &f.code {
            if let Inst::CallNative { native, args, dst } = *i
                && let Some(NativeKind::Table(t, ..)) = native_kind(prog, f, native, args, dst)
                && !tabs.contains_key(&t)
            {
                let did = self.table(&t, false)?;
                let gv = self.module.declare_data_in_func(did, &mut ctx.func);
                tabs.insert(t, gv);
            }
        }
        // The programs of the element loops of a variant (`yavs_rt_eloop`), 8-byte aligned.
        if native {
            for l in yavs_interp::elem_loops(f) {
                let t: Vec<u8> = l.prog.iter().flat_map(|w| w.to_le_bytes()).collect();
                if tabs.contains_key(&t) {
                    continue;
                }
                let did = self.table(&t, true)?;
                let gv = self.module.declare_data_in_func(did, &mut ctx.func);
                tabs.insert(t, gv);
            }
        }
        // Copies of the constants this function takes the address of.
        let mut cons = HashMap::new();
        for i in &f.code {
            if let Inst::AddrOf {
                space: AddrSpace::Const(k),
                ..
            } = *i
                && !cons.contains_key(&k)
                && let Some(yavs_ir::ConstData::Bytes(bytes)) = prog.consts.get(k)
                && bytes.len() <= 4096
            {
                let did = self.table(bytes, false)?;
                let gv = self.module.declare_data_in_func(did, &mut ctx.func);
                cons.insert(k, (gv, bytes.len() as u64));
            }
        }
        ctx.func.signature = if native {
            native_sig(self.sig.call_conv, f)
        } else {
            self.sig.clone()
        };
        ctx.func.name = UserFuncName::user(u32::from(native), id.0);
        let mut natives = HashMap::new();
        let mut bodies: HashMap<FuncRef, Rc<ir::Function>> = HashMap::new();
        // (In `code_key` order: the body, and so its key in the compilation cache, is the same
        // every run.)
        let mut order: Vec<_> = nats.iter().collect();
        order.sort_by_key(|(g, _)| prog.code_key(**g));
        // The id symbols of the copies of subprograms the code names: its own frames' and its
        // callees' (`Gen::fid`).
        let mut ids = HashMap::new();
        let own = (native && prog.is_sub_copy(id)).then_some(id);
        for g in own.into_iter().chain(order.iter().map(|(g, _)| **g)) {
            if prog.is_sub_copy(g) && !ids.contains_key(&g) {
                let c = self.slot(prog, g)?;
                ids.insert(g, self.module.declare_func_in_func(c, &mut ctx.func));
            }
        }
        crate::cache::note_ids(ids.len());
        for (&g, n) in order {
            let fr = n
                .as_ref()
                .map(|n| self.module.declare_func_in_func(n.id, &mut ctx.func));
            natives.insert(g, NatRef { fr });
            if let (Some(fr), Some(n)) = (fr, n)
                && self.inline_max > 0
            {
                bodies.insert(fr, self.body_of(prog, g, n)?);
            }
        }
        let imports = Imports {
            step: self.module.declare_func_in_func(self.step, &mut ctx.func),
            host: self.module.declare_func_in_func(self.host, &mut ctx.func),
            cold_host: self
                .module
                .declare_func_in_func(self.cold_host, &mut ctx.func),
            cold_deref: self
                .module
                .declare_func_in_func(self.cold_deref, &mut ctx.func),
            cold_region: self
                .module
                .declare_func_in_func(self.cold_region, &mut ctx.func),
            hold_check: self
                .module
                .declare_func_in_func(self.hold_check, &mut ctx.func),
            layout_check: self
                .module
                .declare_func_in_func(self.layout_check, &mut ctx.func),
            memo_holds: self
                .module
                .declare_func_in_func(self.memo_holds, &mut ctx.func),
            rare: self.module.declare_func_in_func(self.rare, &mut ctx.func),
            steps: cheap
                .is_some()
                .then(|| self.module.declare_func_in_func(self.steps, &mut ctx.func)),
            signal: self.module.declare_func_in_func(self.signal, &mut ctx.func),
            lcopy: self.module.declare_func_in_func(self.lcopy, &mut ctx.func),
            zero: self.module.declare_func_in_func(self.zero, &mut ctx.func),
            mov: self.module.declare_func_in_func(self.mov, &mut ctx.func),
            fill: self.module.declare_func_in_func(self.fill, &mut ctx.func),
            lfill: self.module.declare_func_in_func(self.lfill, &mut ctx.func),
            memeq: self.module.declare_func_in_func(self.memeq, &mut ctx.func),
            arrcmp: self.module.declare_func_in_func(self.arrcmp, &mut ctx.func),
            arith: self.module.declare_func_in_func(self.arith, &mut ctx.func),
            cat: self.module.declare_func_in_func(self.cat, &mut ctx.func),
            layout_into: self
                .module
                .declare_func_in_func(self.layout_into, &mut ctx.func),
            free: self.module.declare_func_in_func(self.free, &mut ctx.func),
            new: self.module.declare_func_in_func(self.new, &mut ctx.func),
            deopt: self.module.declare_func_in_func(self.deopt, &mut ctx.func),
            deopt_slots: self
                .module
                .declare_func_in_func(self.deopt_slots, &mut ctx.func),
            deopt_end: self
                .module
                .declare_func_in_func(self.deopt_end, &mut ctx.func),
            wait: self
                .module
                .declare_func_in_func(self.kernel[0], &mut ctx.func),
            wait_on: self
                .module
                .declare_func_in_func(self.kernel[1], &mut ctx.func),
            wait_same: self
                .module
                .declare_func_in_func(self.kernel[2], &mut ctx.func),
            drive: self
                .module
                .declare_func_in_func(self.kernel[3], &mut ctx.func),
            drive_bit: self
                .module
                .declare_func_in_func(self.kernel[4], &mut ctx.func),
            codes: self
                .module
                .declare_func_in_func(self.kernel[5], &mut ctx.func),
            planes: self
                .module
                .declare_func_in_func(self.kernel[6], &mut ctx.func),
            native: self
                .module
                .declare_func_in_func(self.kernel[7], &mut ctx.func),
            fast: self
                .module
                .declare_func_in_func(self.kernel[8], &mut ctx.func),
            troot: self
                .module
                .declare_func_in_func(self.kernel[9], &mut ctx.func),
            endstmt: self
                .module
                .declare_func_in_func(self.kernel[10], &mut ctx.func),
            xstep: self
                .module
                .declare_func_in_func(self.kernel[11], &mut ctx.func),
            memo: self
                .module
                .declare_func_in_func(self.kernel[12], &mut ctx.func),
            memo_keep: self
                .module
                .declare_func_in_func(self.kernel[13], &mut ctx.func),
            drive_nat: self
                .module
                .declare_func_in_func(self.kernel[14], &mut ctx.func),
            eloop: self
                .module
                .declare_func_in_func(self.kernel[15], &mut ctx.func),
            layout_word: self
                .module
                .declare_func_in_func(self.kernel[16], &mut ctx.func),
            drive_flush: self
                .module
                .declare_func_in_func(self.kernel[17], &mut ctx.func),
            wait_edge: self
                .module
                .declare_func_in_func(self.kernel[19], &mut ctx.func),
            scan: self
                .module
                .declare_func_in_func(self.kernel[20], &mut ctx.func),
            drive_f: self
                .module
                .declare_func_in_func(self.kernel[21], &mut ctx.func),
            gate_check: self
                .module
                .declare_func_in_func(self.kernel[22], &mut ctx.func),
            image_check: self
                .module
                .declare_func_in_func(self.kernel[23], &mut ctx.func),
            eloop_exec: self
                .module
                .declare_func_in_func(self.kernel[24], &mut ctx.func),
            scatter: self
                .module
                .declare_func_in_func(self.kernel[25], &mut ctx.func),
            gather: self
                .module
                .declare_func_in_func(self.kernel[26], &mut ctx.func),
            drive_src: self
                .module
                .declare_func_in_func(self.kernel[27], &mut ctx.func),
            scatter_cmp: self
                .module
                .declare_func_in_func(self.kernel[28], &mut ctx.func),
            scatter_part: self
                .module
                .declare_func_in_func(self.kernel[29], &mut ctx.func),
            wait_at: self
                .module
                .declare_func_in_func(self.kernel[30], &mut ctx.func),
            timed_out: self
                .module
                .declare_func_in_func(self.kernel[31], &mut ctx.func),
            tables: tabs,
            consts: cons,
            natives,
            ids,
            cc: self.sig.call_conv,
        };
        let cfg = self.module.target_config();
        // `YAVS_CLIFT_BLOCKCOV`: the table of this body, sized once the blocks are known.
        let cov = if blockcov() {
            self.cov_n += 1;
            let did = self
                .module
                .declare_data(&format!("cov{}", self.cov_n), Linkage::Local, true, false)
                .map_err(|e| e.to_string())?;
            Some((did, self.module.declare_data_in_func(did, &mut ctx.func)))
        } else {
            None
        };
        let mut blocks = Vec::new();
        let stepped = gen_func(
            &mut ctx,
            &mut fctx,
            cfg,
            prog,
            f,
            imports,
            id,
            native,
            cov.map(|c| c.1).zip(Some(&mut blocks)),
            crate::blockcov::cold(&crate::blockcov::key(prog, id, native)),
            cheap,
        )?;
        if let Some((did, _)) = cov {
            let mut dd = DataDescription::new();
            dd.define_zeroinit(blocks.len().max(1));
            self.module
                .define_data(did, &dd)
                .map_err(|e| e.to_string())?;
            self.last_cov = Some((did, blocks));
        }
        if !native {
            stack_regs(&mut ctx.func);
        }
        if self.pin {
            // Every caller of a native variant has the view in the register already.
            pin_mem(&mut ctx.func, if native { 1 } else { 2 }, native);
        }
        // `YAVS_CLIFT_CLIF=<function id>`: the Cranelift IR of that function (variant) on stderr.
        if std::env::var("YAVS_CLIFT_CLIF")
            .is_ok_and(|v| v == "all" || v.parse::<u32>().is_ok_and(|n| n == id.0))
        {
            eprintln!(
                "clif of {} f{}:\n{}",
                if native { "variant" } else { "frame code" },
                id.0,
                ctx.func.display()
            );
        }
        if self.inline_max > 0 && !bodies.is_empty() {
            let inl = Inl {
                bodies: &bodies,
                max: self.inline_max,
                budget: 4 * self.inline_max.max(500),
            };
            ctx.inline(inl)
                .map_err(|e| format!("Cranelift inline: {e:?}"))?;
        }
        near_calls(&mut ctx.func, &self.callbacks, self.near);
        Ok((ctx, stepped))
    }

    pub fn finalize(&mut self) -> Result<(), Error> {
        self.module
            .finalize_definitions()
            .map_err(|e| e.to_string())?;
        for (name, key, did, blocks) in std::mem::take(&mut self.covs) {
            let (at, _) = self.module.get_finalized_data(did);
            self.cov_at.push(at as usize);
            crate::blockcov::register(name, key, at as usize, blocks);
        }
        if let Some(list) = self.perfmap.take() {
            // `YAVS_CLIFT_CODEDIR=<dir>`: the machine code of each function as `<name>.bin`,
            // for `objdump -D -b binary -mi386:x86-64` against `perf script` addresses.
            let dir = std::env::var_os("YAVS_CLIFT_CODEDIR");
            for (name, id, size, map) in &list {
                let at = self.module.get_finalized_function(*id) as usize;
                yavs_rt::perfmap::append(at, *size, name);
                if let Some(d) = &dir {
                    // SAFETY: the finalized function owns `size` bytes of code at `at`.
                    let code = unsafe { std::slice::from_raw_parts(at as *const u8, *size) };
                    let file: String = name
                        .chars()
                        .take(100)
                        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                        .collect();
                    let _ =
                        std::fs::write(std::path::Path::new(d).join(format!("{file}.bin")), code);
                    let text: String = map
                        .iter()
                        .map(|(a, b, l)| format!("{a} {b} {l}\n"))
                        .collect();
                    let _ = std::fs::write(
                        std::path::Path::new(d).join(format!("{file}.srcmap")),
                        text,
                    );
                }
            }
            self.perfmap = Some(Vec::new());
        }
        Ok(())
    }

    /// The entry of a defined function after `finalize`.
    pub fn entry(&self, id: ClifId) -> RunFn {
        let p = self.module.get_finalized_function(id);
        // SAFETY: `define` generated the function with the `RunFn` signature.
        unsafe { std::mem::transmute::<*const u8, RunFn>(p) }
    }
}

struct Imports {
    step: FuncRef,
    host: FuncRef,
    signal: FuncRef,
    lcopy: FuncRef,
    zero: FuncRef,
    mov: FuncRef,
    fill: FuncRef,
    lfill: FuncRef,
    memeq: FuncRef,
    arrcmp: FuncRef,
    arith: FuncRef,
    cat: FuncRef,
    /// `yavs_rt_layout_into(env, mem, ty, desc, dsz, n) -> address`: the `n` words of a layout from
    /// the interpreter's layout memo in new temporary memory, 0 when it declines.
    layout_into: FuncRef,
    /// `yavs_rt_free(env, mem, handle, cell) -> 1 | 0`: a deallocation, 0 when the host declines.
    free: FuncRef,
    /// `yavs_rt_new(env, mem, ty | shared << 32, desc, dsize | fill << 32, src, size) -> handle`:
    /// an allocation, 0 when the host declines.
    new: FuncRef,
    deopt: FuncRef,
    deopt_slots: FuncRef,
    deopt_end: FuncRef,
    wait: FuncRef,
    wait_on: FuncRef,
    wait_same: FuncRef,
    drive: FuncRef,
    cold_host: FuncRef,
    cold_deref: FuncRef,
    cold_region: FuncRef,
    hold_check: FuncRef,
    /// `yavs_rt_layout_check(env, ty, desc, dsz, k, w)`: the check mode of `Gen::dyn_layout`.
    layout_check: FuncRef,
    /// `yavs_rt_memo_holds`: the check of an inline memo hit (debug builds).
    memo_holds: FuncRef,
    rare: FuncRef,
    /// `yavs_rt_steps`, declared only in a body with a block that never ran (`YAVS_CLIFT_CHEAP`).
    steps: Option<FuncRef>,
    drive_bit: FuncRef,
    codes: FuncRef,
    planes: FuncRef,
    native: FuncRef,
    fast: FuncRef,
    troot: FuncRef,
    endstmt: FuncRef,
    xstep: FuncRef,
    /// `yavs_rt_memo` and `yavs_rt_memo_keep`: the memo of pure calls.
    memo: FuncRef,
    memo_keep: FuncRef,
    /// `yavs_rt_drive_nat(env, mem, driver, lo, len, wave, flags) -> u32`: `drive` for a native frame,
    /// 0 when nothing was done (no frame view).
    drive_nat: FuncRef,
    /// `yavs_rt_eloop(env, mem, prog, nprog, inputs, ind, bound, step, depth, fhi, slots,
    /// slots_len) -> iterations`: the element loops of a native frame (#757).
    eloop: FuncRef,
    /// `yavs_rt_eloop_exec(src, s_e0, s_step, dst, d_e0, d_step, code, m) -> iterations`: a loop
    /// planned in the code itself (`Gen::eloop_plan`).
    eloop_exec: FuncRef,
    /// `yavs_rt_layout_word(env, ty, desc, dsz, k) -> i64`: one word of a layout from the
    /// interpreter's layout memo, -1 when it declines.
    layout_word: FuncRef,
    /// `yavs_rt_drive_flush(env, mem, entries, n) -> u32`: the kept scalar drives (`Batch`).
    drive_flush: FuncRef,
    /// `yavs_rt_wait_edge(env, mem, lo, len, kind) -> u32`: a `WaitEdge` on the kernel itself.
    wait_edge: FuncRef,
    /// `yavs_rt_scan(env, mem, ctl, dope, base, i0, x, e, delta, out, depth) -> iterations`.
    scan: FuncRef,
    /// `yavs_rt_drive_f(mem, pc, driver, lo, wave, len_inertial) -> u32`: a `Drive` of a frame
    /// waveform at a constant reference, the target's form found by the callee.
    drive_f: FuncRef,
    /// `yavs_rt_gate_check(mem, pc, driver, lo, len, value, form, entries, kept)`: a skip against
    /// the full test, with the drives kept in the batch, which the kernel cannot see.
    gate_check: FuncRef,
    /// `yavs_rt_image_check(mem, pc, kept)`: a whole record skip or copy against the full test.
    image_check: FuncRef,
    /// `yavs_rt_scatter(mem, pc, driver, data, len_inertial, direct) -> u32`: a whole record drive
    /// whose plan compares no more.
    scatter: FuncRef,
    /// `yavs_rt_gather(mem, pc, out, size, direct) -> u32`: a whole record read whose plan has no
    /// image.
    gather: FuncRef,
    /// `yavs_rt_drive_src(mem, driver, lo, len, data, n) -> u32`: a fused whole-value drive from
    /// the value itself (`yavs_interp::FusedCopy`), 0 when not taken.
    drive_src: FuncRef,
    /// `yavs_rt_scatter_cmp(mem, pc, driver, data, len_inertial, cell) -> u32`: a whole record
    /// drive that missed the image compare, compared run by run.
    scatter_cmp: FuncRef,
    /// `yavs_rt_scatter_part(mem, pc, driver, data, len_inertial, part, first, outer) -> u32`: a
    /// zero-delay drive of a part of a record signal.
    scatter_part: FuncRef,
    /// `yavs_rt_wait_at(env, regs, mem, pc, t, rel) -> u32`: a `WaitAt` or `WaitFor` and its
    /// `Suspend`.
    wait_at: FuncRef,
    /// `yavs_rt_timed_out(mem) -> u32`: `TimedOut` (2: step it).
    timed_out: FuncRef,
    tables: HashMap<Vec<u8>, GlobalValue>,
    /// Copies of the constants (up to 4 KiB of bytes) the function takes the address of, which
    /// never change: reads of them need no lookup.
    consts: HashMap<yavs_ir::ConstId, (GlobalValue, u64)>,
    natives: HashMap<FuncId, NatRef>,
    /// The id symbols of copies of subprograms (`Jit::slot`).
    ids: HashMap<FuncId, FuncRef>,
    /// The calling convention of the variants (`native_sig`).
    cc: CallConv,
}

/// A call to a native-frame variant from a function being built: direct (`fr`) when the variant
/// is in this module, else through `Mem::ntab`.
/// The compare of a drive with the signal's current value in the generated code
/// (`YAVS_INLCMP`: `off`; `check` asks the kernel's full test at every skip, always in debug builds).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InlCmp {
    Off,
    On,
    Check,
}

fn inlcmp_mode() -> InlCmp {
    static MODE: std::sync::OnceLock<InlCmp> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("YAVS_INLCMP").as_deref() {
        Ok("off") => InlCmp::Off,
        Ok("check") => InlCmp::Check,
        _ if cfg!(debug_assertions) => InlCmp::Check,
        _ => InlCmp::On,
    })
}

/// A whole record gather copied from its image and a whole record scatter compared with it in the
/// generated code (`YAVS_IMAGE_INLINE=off`, `=noread`: scatters only, `=nodrive`: gathers only,
/// `=nodirect`: no `yavs_rt_scatter`; `YAVS_IMAGE_CHECK` asks the full test at every one, always
/// in debug builds).
fn image_inline() -> Result<&'static str, ()> {
    static WHICH: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    WHICH
        .get_or_init(|| std::env::var("YAVS_IMAGE_INLINE").ok())
        .as_deref()
        .ok_or(())
}

fn image_mode() -> InlCmp {
    static MODE: std::sync::OnceLock<InlCmp> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        if image_inline() == Ok("off") {
            InlCmp::Off
        } else if cfg!(debug_assertions)
            || std::env::var_os("YAVS_IMAGE_CHECK").is_some_and(|v| v != "0")
        {
            InlCmp::Check
        } else {
            InlCmp::On
        }
    })
}

#[derive(Clone, Copy)]
struct NatRef {
    fr: Option<FuncRef>,
}

/// The signature of a native-frame variant, the LLVM tier's: `(env, mem, depth, [up1, up2], cells...)
/// -> i64`, the static links of a nested function after `depth`, a cell per parameter and two for
/// a signal; the value (0 for none). A frame recorded for materialisation (`yavs_rt_deopt`) is
/// signalled by `Mem::ndeopt` after the call.
fn native_sig(cc: CallConv, f: &Func) -> Signature {
    let mut s = Signature::new(cc);
    s.params.extend([AbiParam::new(I64); 3]);
    if f.parent.is_some() {
        s.params.extend([AbiParam::new(I64); 2]);
    }
    for p in &f.params {
        s.params.push(AbiParam::new(I64));
        if p.width == Width::Sig {
            s.params.push(AbiParam::new(I64));
        }
    }
    s.returns.push(AbiParam::new(I64));
    s
}

/// Inlines the native-frame variants that are small, up to a budget of Cranelift instructions
/// per caller (`YAVS_CLIFT_INLINE`: the largest callee, 0 for none).
struct Inl<'a> {
    bodies: &'a HashMap<FuncRef, Rc<ir::Function>>,
    max: usize,
    budget: usize,
}

impl Inline for Inl<'_> {
    fn inline(
        &mut self,
        _caller: &ir::Function,
        _call: ir::Inst,
        _opcode: ir::Opcode,
        callee: FuncRef,
        _args: &[Value],
    ) -> InlineCommand<'_> {
        match self.bodies.get(&callee) {
            // Cranelift's inliner copies a callee's symbol (`symbol_value` of a constant or a
            // table) with the callee's name reference, which names another symbol in the caller
            // (#765): a body that has one stays a call.
            Some(n)
                if n.global_values
                    .values()
                    .any(|g| matches!(g, ir::GlobalValueData::Symbol { .. })) =>
            {
                InlineCommand::KeepCall
            }
            Some(n) => {
                let size = n.dfg.num_insts();
                if size <= self.max && size <= self.budget {
                    self.budget -= size;
                    InlineCommand::Inline {
                        callee: Cow::Borrowed(n.as_ref()),
                        visit_callee: false,
                    }
                } else {
                    InlineCommand::KeepCall
                }
            }
            None => InlineCommand::KeepCall,
        }
    }
}

/// Instructions that only change the temporary area or a register: the interpreter's own function
/// for them (`TierHost::signal`) runs them without its generic dispatch.
fn via_signal(i: &Inst) -> bool {
    matches!(
        i,
        Inst::TempRoot { .. }
            | Inst::NewFrame { .. }
            | Inst::Stmt
            | Inst::Deref { .. }
            | Inst::MemEq { .. }
            | Inst::Cat { .. }
    )
}

/// A signal reference of constants (`Inst::SigVal`), or (`run`) of a constant signal and length at
/// an element known only at run time, in `dst`'s low half and proved inside the signal there.
#[derive(Clone, Copy)]
struct SigConst {
    dst: Reg,
    sig: u32,
    off: i64,
    len: i64,
    run: bool,
}

/// The out-of-line part of a fixed signal read: the table, the entry's offset in it, the element,
/// the register it defines and the block that steps the instruction.
#[derive(Clone, Copy)]
struct FixedRead {
    tab: Value,
    at: i64,
    off: i64,
    dst: Reg,
    step: Block,
}

/// A native result copied into an element from the words its in-place way computed
/// (`in_place_results`): parameters of the call's join. `at` is the address of its temporary, 0 on
/// the native's way, where the native made it; its `bytes` not zeroed, `put` the words to
/// store there at a way out; `words` the four plane words of its first block; `p` its data
/// pointer.
#[derive(Clone)]
struct ResFill {
    load: u32,
    copy: u32,
    at: Value,
    bytes: u64,
    put: Vec<(i32, Value)>,
    words: [Value; 4],
    p: Value,
}

/// What `Gen::ieee_put` keeps of a result copied from its words before the join: the temporary's
/// address, the words to store there by offset, the first block's planes, the data pointer and the
/// temporary's size.
type Lazy = (Value, Vec<(i32, Value)>, [Value; 4], Value, u64);

/// A slow path left to emit after the function body: step `inst` at `pc` and go on at `join`.
#[derive(Clone, Copy)]
struct Slow {
    block: Block,
    join: Block,
    pc: u32,
    keep: bool,
    /// Through `yavs_rt_signal` with this edge argument instead of `yavs_rt_step`.
    edge: Option<u32>,
    /// A fixed signal read of a signal without codes (`Gen::sig_read_fixed`): the other forms, out
    /// of line, instead of a step.
    read: Option<FixedRead>,
    /// In a native frame: `yavs_rt_endstmt` (the end of a statement that recorded temporaries)
    /// instead of leaving.
    endstmt: bool,
    /// In a native frame: the interpreter executes the instruction on a frame of its own
    /// (`native_step`) and the code goes on, instead of leaving.
    xstep: bool,
}

/// A region an address parameter of a native frame points into (`Gen::pres`), `[host pointer of
/// its start, length]` in a stack slot, length 0 where it is not held. A stable activation never
/// asks again: the pair is the values the entry resolved (`val`), which stay in registers where
/// the allocator can keep them.
#[derive(Clone, Copy)]
struct Held {
    ss: StackSlot,
    val: Option<(Value, Value)>,
    write: bool,
    /// The parameter's address.
    addr: Value,
    /// The flags of `yavs_rt_region`.
    flags: u32,
}

/// A `Deref` of a native frame: where its handle was loaded from (`handle_slot`), the handle's
/// register until it is written, its value, the result register and its object. A later `Deref`
/// of the same register or value, or of the same slot after one compare, reuses the object while
/// the result register still holds it.
#[derive(Clone, Copy)]
struct Found {
    slot: Option<u64>,
    reg: Option<Reg>,
    h: Value,
    dst: Reg,
    obj: ObjRef<Value>,
}

struct Gen<'a> {
    b: FunctionBuilder<'a>,
    /// The program (the constant pool: descriptors `const_dim` reads at compile time).
    prog: &'a Program,
    imp: Imports,
    env: Value,
    regs: Value,
    mem: Value,
    exit: Block,
    /// Values of registers loaded or stored since the block began (invalidated at block
    /// starts, joins and after every callback).
    cache: Vec<Option<Value>>,
    slows: Vec<Slow>,
    /// Kinds of the instructions left to the interpreter whole (`step`).
    stepped: Vec<String>,
    /// What is known about each register at the current instruction (`track`).
    known: Vec<Option<Known<Value>>>,
    /// The interval of each integer register at the current instruction, as far as `known` goes
    /// (`yavs_ir::opt::iv_after`; a register's checks and arithmetic that passed).
    iv: Vec<Option<yavs_ir::opt::Iv>>,
    /// An interval the instruction being generated proves for its result beyond `iv_after` (a
    /// `Pos` in a descriptor of the constant pool, a logic code), entered by `iv_track`.
    iv_next: Option<(Reg, yavs_ir::opt::Iv)>,
    /// The object the instruction being generated found for its result register: entered in
    /// `known` once `track` has run for it (`ObjRef`).
    objnew: Option<(Reg, ObjRef<Value>)>,
    /// Recent `Deref`s of a native frame, for `deref`'s reuse.
    derefs: Vec<Found>,
    /// An upper bound of an object offset an `Index` tested (`IDX_LIMIT`): a constant offset
    /// past it needs no test of its own.
    vmax: HashMap<Value, u64>,
    /// The element operands of the native call being generated that are read where they are
    /// (`in_place_operands`): their temporaries are made only on the call's rare way.
    inplace: Vec<InPlace>,
    /// The pcs after the first of such a call's temporaries up to the call, to that first pc: the
    /// interpreter entered in between would find a temporary not made, so a way out there leaves at
    /// the first instead, from where the instructions run again with the same values.
    redirect: HashMap<u32, u32>,
    /// Native results copied into an element from their words (`in_place_results`), by call pc.
    results: HashMap<u32, InResult>,
    /// Such a result between its call and its `LCopy`, and by pc there what a way out stores into
    /// its temporary first (`fill_result`).
    resfill: Option<ResFill>,
    fills: HashMap<u32, ResFill>,
    /// The source words of the `LCopy` being generated, in place of its source's planes.
    fwd: Option<[Value; 4]>,
    /// Registers holding the result of a `std_ulogic` table in this block, and the one the last
    /// instruction wrote: a code of the nine, no test.
    codes: Vec<Reg>,
    code_new: Option<Reg>,
    /// The regions the address parameters of a native frame point into (`hold_addrs`), resolved at
    /// the entry and asked again where a heap may have changed (`hold_recheck`):
    /// `Known::Param(k)` is `pres[k]`.
    pres: Vec<Held>,
    /// The region of the frame one and two static links up held as `pres[k]` (`hold_ups`): what
    /// `Known::Up` addresses of a native frame are tested against.
    ups: [Option<u16>; 2],
    /// The package data held as `pres[k]` (`hold_pkgs`), by package: what `Known::Param` of an
    /// `AddrOf Pkg` register names.
    pkgs: Vec<(u32, u16)>,
    /// Where the heaps' generation the regions were resolved at is kept.
    hold_gen: Option<StackSlot>,
    /// The frame's size in bytes (`Func::frame`): the slots of every frame of the function.
    frame_len: u64,
    /// The composite variables in the frame of a process: their bytes (`opt/proc_objects.rs`).
    objs: Vec<(u32, u32)>,
    /// The pointer to the frame's slots, loaded once per run of straight code.
    slots: Option<Value>,
    /// Memory flags per alias region: the register array, guest memory (slots, temporaries,
    /// objects), the `Mem` view. Cranelift forwards and drops accesses within a region.
    rf: MemFlagsData,
    gf: MemFlagsData,
    mf: MemFlagsData,
    /// Set for a native-frame variant.
    nat: Option<Nat>,
    /// Why a native-frame variant cannot be made.
    bad: Option<String>,
    /// A variant keeps its registers in Cranelift variables (the register array is written only
    /// where the frame is recorded for the interpreter, `spill`); empty in frame mode.
    vars: Vec<Variable>,
    /// Registers live before each instruction (`spill` stores only those), when the function is
    /// small enough for the analysis.
    live: Option<Live>,
    /// The registers the interpreter starts a frame with (`preloaded`): never variables, their
    /// values are constants or frame addresses made where they are used (`ld`).
    pre: Vec<Option<(AddrSpace, u32)>>,
    /// The high half of the addresses of this variant's frame (`Nat`).
    frame_hi: Option<Value>,
    /// The registers defined once by a constant (`fixed_consts`).
    fixed: Vec<Option<i64>>,
    /// The jump count of a process that never suspends (`TierFrame::spin`) while compiled code
    /// runs: loaded at the entry, stored back by the exit block.
    spin: Option<Variable>,
    /// The scalar drives of this activation kept for one host call, when the process has any.
    batch: Option<Batch>,
    /// Frame mode: the registers the interpreter starts every frame with (`preloads`), which
    /// compiled code never stores.
    preset: Vec<bool>,
    /// Frame mode, deferred register stores (`docs/decisions.md` "Cranelift tier, round 7"): the
    /// value of each register not yet stored to the frame, defined by an earlier instruction.
    pend: Vec<Option<Value>>,
    /// The registers `pend` may have a value of (a superset).
    plist: Vec<u32>,
    /// The registers the instruction being generated defined without a store (`defer`).
    fresh: Vec<u32>,
    /// The instruction being generated defers its definitions (`quiet`).
    defer: bool,
    /// Frame mode with the entry's test of the signal table (`sig_hi`): a constant signal
    /// reference needs no test of its own.
    sig_ok: bool,
    /// The highest signal index of the body's `SigVal`s (the table test of the entry covers it).
    sig_max: u32,
    /// The `SigVal` of constants just before this instruction, and the one to hand to the next.
    sigval: Option<SigConst>,
    sigval_next: Option<SigConst>,
    /// Frame mode, a copy: the references of this block at a run-time element (`SigConst::run`),
    /// and the one the instruction being generated makes, entered after `track`.
    sdyn: Vec<SigConst>,
    sdyn_new: Option<SigConst>,
    /// The references of this block a `SigSlice` of a constant length made, and that length (a
    /// guess `sig_entry` tests), with the one the instruction being generated makes.
    slices: Vec<(Reg, i64)>,
    slice_new: Option<(Reg, i64)>,
    /// What this body may assume about its instance's signals: frame-mode code of a process copy
    /// (`Program::facts`); instances with other facts have another copy.
    facts: Option<&'a yavs_ir::InstFacts>,
    /// Its pc.
    pc: u32,
    /// Registers live over more than `MAX_SPAN` instructions: stored at the definition, unless
    /// the definition's own value dies soon (`short`).
    keep: Vec<bool>,
    /// By pc, a quiet instruction whose definitions are all dead within `MAX_SPAN` instructions of
    /// it in its block (`short_defs`): deferred even where their register is in `keep`.
    short: Vec<bool>,
    /// What a slow path's block stores before the step (the deferred registers live at its pc),
    /// by slow block; and the registers its join takes as block parameters, by join block.
    snaps: HashMap<Block, Vec<(u32, Value)>>,
    jparams: HashMap<Block, Vec<u32>>,
    /// A subprogram nested in another: addresses of unknown space try the enclosing frame first.
    nested: bool,
    /// A broken invariant of the deferral (a deferred value lost at a block start).
    broken: Option<String>,
    /// Frame mode: the frame offset a pointer loaded from a slot was stored as (`slot_targets`),
    /// by register: a guess, tested at its use (`Gen::host`).
    fguess: Vec<Option<u64>>,
    /// The guess the instruction being generated makes for its result, entered after `track`.
    fnew: Option<(Reg, u64)>,
}

/// The instructions a deferred register may be live over and still be deferred (`Gen::keep`).
const MAX_SPAN: u32 = 4;

/// By pc, whether the instruction is quiet and every value it defines is dead within `MAX_SPAN`
/// instructions of it in its block: no later use, or its register defined again. Such a value is
/// stored only where the frame is looked at before it dies, whatever its register's other values do.
fn short_defs(f: &Func, l: &Live) -> Vec<bool> {
    let live = |pc: usize, r: Reg| {
        let r = r.0 as usize;
        l.row(pc)
            .get(r / 64)
            .is_some_and(|w| w >> (r % 64) & 1 != 0)
    };
    let defs = |i: &Inst| {
        let mut d = Vec::new();
        i.visit(&mut |r, role, t| {
            if role == yavs_ir::Role::Def {
                d.push(r);
                if t == Some(yavs_ir::RegTy::Sig) {
                    d.push(Reg(r.0 + 1));
                }
            }
        });
        d
    };
    let mut out = vec![false; f.code.len()];
    for (_, bl) in f.blocks.iter() {
        let end = bl.end as usize;
        for (pc, i) in f.code.iter().enumerate().take(end).skip(bl.start as usize) {
            // (A signal read defers only in its inline forms; `st` stores the others.)
            if !quiet(i) && !matches!(i, Inst::SigReadScalar { .. }) {
                continue;
            }
            let ds = defs(i);
            out[pc] = !ds.is_empty()
                && ds.iter().all(|&r| {
                    (pc + 1..end.min(pc + 1 + MAX_SPAN as usize))
                        .any(|q| !live(q, r) || defs(&f.code[q]).contains(&r))
                });
        }
    }
    out
}

/// Frame-mode instructions that leave the frame to the interpreter only through `leave_at` at
/// their own pc or a slow path, and call out to nothing that reads the registers: deferred
/// stores of earlier instructions pass them, and their own definitions are deferred.
fn quiet(i: &Inst) -> bool {
    match *i {
        Inst::FBin { op, .. } => !matches!(op, FOp::PowI | FOp::Pow),
        Inst::Bin { op, .. } | Inst::BinRange { op, .. } => op != IntOp::Pow,
        Inst::AddrOf { space, off, .. } => {
            addr_const(space, off).is_some() || matches!(space, AddrSpace::Up(1..=2))
        }
        _ => matches!(
            i,
            Inst::Const { .. }
                | Inst::ConstF { .. }
                | Inst::Move { .. }
                | Inst::Select { .. }
                | Inst::Un { .. }
                | Inst::FUn { .. }
                | Inst::IToF { .. }
                | Inst::FToI { .. }
                | Inst::FToIRange { .. }
                | Inst::Cmp { .. }
                | Inst::FCmp { .. }
                | Inst::Bool { .. }
                | Inst::Check { .. }
                | Inst::FCheck { .. }
                | Inst::Index { .. }
                | Inst::Load { .. }
                | Inst::Store { .. }
                | Inst::Copy { .. }
                | Inst::Zero { .. }
                | Inst::DopeLen { .. }
                | Inst::Pos { .. }
                | Inst::BoundsLen { .. }
                | Inst::BoundsPos { .. }
                | Inst::BoundsSlice { .. }
                | Inst::SlicePos { .. }
                | Inst::Alloc { .. }
                | Inst::LCopy { .. }
                | Inst::SubtypeCheck { .. }
                | Inst::SigVal { .. }
                | Inst::MakeDope { .. }
        ),
    }
}

/// The `LayoutOf`s of a static layout whose one use is the load of the size (its first word)
/// right after it, in the same block: the register that load defines (`Fx::size_of`).
fn static_sizes(prog: &Program, f: &Func, enters: &[bool]) -> Vec<Option<Reg>> {
    let mut uses = vec![0u32; f.reg_ty.len()];
    for inst in &f.code {
        inst.visit(&mut |r, role, _| {
            if role == yavs_ir::Role::Use
                && let Some(u) = uses.get_mut(r.0 as usize)
            {
                *u = u.saturating_add(1);
            }
        });
    }
    for &r in &f.operands {
        if let Some(u) = uses.get_mut(r.0 as usize) {
            *u = u.saturating_add(1);
        }
    }
    (0..f.code.len())
        .map(|pc| {
            let Inst::LayoutOf { dst, ty, .. } = f.code[pc] else {
                return None;
            };
            match f.code.get(pc + 1) {
                Some(&Inst::Load {
                    dst: d,
                    addr,
                    w: Width::B8,
                }) if addr == dst
                    && uses.get(dst.0 as usize) == Some(&1)
                    && !enters.get(pc + 1).copied().unwrap_or(true)
                    && static_layout(prog, ty).is_some() =>
                {
                    Some(d)
                }
                _ => None,
            }
        })
        .collect()
}

/// Zero-delay scalar logic drives (`yavs_interp::ScalarDrive`, `batched_drives`) are not handed to
/// the kernel one by one: the process appends `(signal reference, driver | code | pc)` to
/// `entries` (`yavs_interp::DRIVE_BATCH` of them, `count` in use) and `Gen::batch_flush` hands them
/// over in one `TierHost::drive_bits` call before anything that could look at a driver or run
/// other code (every instruction but `batch_pure` ones) and in the exit block, as the LLVM
/// lowering does.
#[derive(Clone, Copy)]
struct Batch {
    entries: StackSlot,
    count: Variable,
}

/// A value of an element loop's plan: at the first and the last iteration, its change per
/// iteration, and a bound of that change's size when one is known (no overflow test on it).
#[derive(Clone, Copy)]
struct EloopVal {
    first: Value,
    change: Value,
    last: Value,
    most: Option<u64>,
}

impl EloopVal {
    /// A value that does not change (`zero` holds 0).
    fn fixed(v: Value, zero: Value) -> Self {
        EloopVal {
            first: v,
            change: zero,
            last: v,
            most: Some(0),
        }
    }
}

/// What a native-frame variant has instead of the interpreter's frame.
struct Nat {
    func: u32,
    nregs: u64,
    /// The frame index of this activation, and the high halves of the addresses of the frames one
    /// and two static links up (-1: none).
    depth: Value,
    up: [Value; 2],
    /// The frame's slots on the native stack.
    slots: Value,
    /// The temporary area's length at entry: where `Stmt` trims to.
    /// The cell (a stack address) holding the temporary area's length the frame's statements trim
    /// to: the length at entry, raised by a `NewFrame` the frame's own statements must not free.
    temp_base: TempBase,
    /// The byte ranges of the slots in use when no address of the frame leaves the function
    /// (`closed_frame`): the frame is not registered in `Mem::nslots`, only these are zeroed at
    /// entry and handed to the interpreter when the frame is recorded.
    closed: Option<Vec<(u64, u64)>>,
    /// Slots kept as variables (closed frames): offset, width, variable.
    svars: Vec<(u32, Width, Variable)>,
}

/// Where a variant keeps the temporary area's length its statements trim to.
#[derive(Clone, Copy)]
enum TempBase {
    /// The length at entry (no `NewFrame` raises it).
    Len(Value),
    /// A cell (a stack address) holding it.
    Cell(Value),
}

/// The slots of a closed frame that can live in variables: one width, accessed only through
/// `Load` and `Store` of the address registers `pre` names, overlapping no access of another
/// offset or width. A signal reference (two cells) stays in memory.
fn slot_vars(f: &Func, pre: &[Option<(AddrSpace, u32)>]) -> Vec<(u32, Width)> {
    let mut acc: Vec<(u32, Width)> = f.params.iter().map(|p| (p.slot, p.width)).collect();
    for i in &f.code {
        if let Inst::Load { addr, w, .. } | Inst::Store { addr, w, .. } = *i
            && let Some(Some((AddrSpace::Frame, off))) = pre.get(addr.0 as usize)
        {
            acc.push((*off, w));
        }
    }
    let mut out: Vec<(u32, Width)> = Vec::new();
    for &(o, w) in &acc {
        let end = o + w.bytes();
        let clash = acc
            .iter()
            .any(|&(o2, w2)| (o2, w2) != (o, w) && o2 < end && o < o2 + w2.bytes());
        if !clash && w != Width::Sig && !out.contains(&(o, w)) {
            out.push((o, w));
        }
    }
    out
}

/// The parts of `ranges` that no slot variable covers.
fn gaps(ranges: &[(u64, u64)], svars: &[(u32, Width, Variable)]) -> Vec<(u64, u64)> {
    let mut vars: Vec<(u64, u64)> = svars
        .iter()
        .map(|&(o, w, _)| (u64::from(o), u64::from(o) + u64::from(w.bytes())))
        .collect();
    vars.sort_unstable();
    let mut out = Vec::new();
    for &(lo, hi) in ranges {
        let mut at = lo;
        for &(a, b) in vars.iter().filter(|&&(a, b)| a < hi && lo < b) {
            if a > at {
                out.push((at, a));
            }
            at = at.max(b);
        }
        if at < hi {
            out.push((at, hi));
        }
    }
    out
}

/// The value a load of `w` reads back from a slot that was stored `v`.
fn canon(b: &mut FunctionBuilder<'_>, w: Width, v: Value) -> Value {
    match w {
        Width::B1 => {
            let x = b.ins().ireduce(I8, v);
            b.ins().uextend(I64, x)
        }
        Width::B4 => {
            let x = b.ins().ireduce(I32, v);
            b.ins().sextend(I64, x)
        }
        _ => v,
    }
}

/// The instructions a native frame has the interpreter execute on a frame of its own: those of the
/// LLVM tier (`xstep_ok`) and the ones it lowers inline that this tier does not (`TierHost::native_step`
/// steps any instruction that needs only registers and memory the host reaches).
fn xstep_wide(f: &Func, i: &Inst) -> bool {
    xstep_ok(f, i)
        || matches!(
            i,
            Inst::NewFrame { .. }
                | Inst::Fill { .. }
                | Inst::Cat { .. }
                | Inst::SlicePos { .. }
                | Inst::MemEq { .. }
                | Inst::ArrCmp { .. }
        ) && {
            let n = f.reg_ty.len() as u32;
            let (uses, defs) = yavs_interp::inst_regs(f, i);
            uses.iter().chain(&defs).all(|r| r.0 < n)
        }
}

/// A size or offset operand of `host`: known at compile time or in a value.
#[derive(Clone, Copy)]
enum Op {
    C(u64),
    V(Value),
}

/// The multiplier of the memo's key hash (`yavs_interp` `pmemo::hash`).
const MEMO_K: u64 = 0x517c_c1b7_2722_0a95;

/// A memoised call compiled code probes by itself (`Gen::memo_inline`): per argument a scalar
/// (false) or a flat logic array of one dimension (true), and the result's kind.
struct MemoShape {
    flat: Vec<bool>,
    ret_flat: bool,
}

impl MemoShape {
    /// `None` where the host probes alone (an array with a descriptor in memory, other elements).
    fn of(sig: &yavs_ir::MemoSig) -> Option<MemoShape> {
        let flat = |a: &MemoArg| match a {
            MemoArg::Scalar => Some(false),
            MemoArg::Flat(x) if x.logic && x.dims == 1 => Some(true),
            _ => None,
        };
        Some(MemoShape {
            flat: sig.args.iter().map(flat).collect::<Option<_>>()?,
            ret_flat: flat(&sig.ret)?,
        })
    }
}

/// `YAVS_COUNTERS`: the sites lowered so far of an `is_x` or reduction of a vector computed in
/// place (`Gen::ieee_native`), of a `Cat` of bytes (`Gen::cat_bytes`), of a `LayoutOf` from the
/// layout memo (`Gen::layout_into`), of a real rounded to an integer (`Gen::f_to_i`), of an
/// `ieee` op of two blocks (`Gen::ieee_wide`), of a gate that may meet a metavalue
/// (`Gen::gate_planes`), of an `LCopy` of a count known at run time only (`Gen::lcopy_inline`)
/// of a test merged into another or settled by an interval (a product's range, a constant-pool
/// `Pos`), of a call of a cheap memoisable function (`MemoSig::dear`), made without the memo's
/// probe, of an element operand of an `ieee` native read where it is (`in_place_operands`), of
/// its result copied into an element from its words (`in_place_results`), of a `Deref` that
/// takes an object found before (`Gen::deref`) and of a layout word computed from its descriptor
/// (`Gen::dyn_layout`).
static SITES: [std::sync::atomic::AtomicUsize; 13] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; 13];

/// `[is_x or reduction of a vector, Cat of bytes, LayoutOf from the memo, real to integer, ieee
/// op over 64 elements, gate with the tables for metavalues, LCopy of a run-time count, merged or
/// settled test, call without the memo's probe, element operand read in place, result copied
/// from its words, Deref reused, layout word computed]` sites lowered so far (`YAVS_COUNTERS`).
pub fn inline_sites() -> [usize; 13] {
    SITES
        .each_ref()
        .map(|a| a.load(std::sync::atomic::Ordering::Relaxed))
}

/// The most descriptor dimensions a layout word is computed from in the code (`dyn_layout`); a
/// larger descriptor asks the interpreter's memo, which compares it (one call, a memory compare).
const DYN_LAYOUT_DIMS: u32 = 8;

/// A word of a layout `Gen::dyn_layout` computes: known when the code is made, or a value.
#[derive(Clone, Copy)]
enum Dv {
    C(u64),
    /// A value, its largest value and a power of two it is a multiple of.
    V(Value, u128, u64),
}

impl Dv {
    /// The largest value and a power of two the word is a multiple of.
    fn bound(self) -> (u128, u64) {
        match self {
            Dv::C(0) => (0, 1 << 63),
            Dv::C(c) => (u128::from(c), 1 << c.trailing_zeros()),
            Dv::V(_, max, al) => (max, al),
        }
    }
}

/// The longest dimension `Gen::dyn_layout` computes with; a longer one asks the interpreter.
const DYN_LAYOUT_LEN: u64 = 1 << 32;

/// A layout `Gen::dyn_layout` computed: its size, alignment, element count and words (those of
/// `Ty::layout`).
struct DynLayout {
    size: Dv,
    align: u64,
    count: Dv,
    words: Vec<Dv>,
}

/// `l` as `Gen::dyn_layout` returns a layout.
fn fixed_layout(l: yavs_ir::Layout) -> DynLayout {
    let mut w = vec![l.size, l.align];
    if l.offsets.is_empty() {
        w.extend([l.stride, l.count]);
    } else {
        w.extend(&l.offsets);
    }
    DynLayout {
        size: Dv::C(l.size),
        align: l.align,
        count: Dv::C(l.count),
        words: w.into_iter().map(Dv::C).collect(),
    }
}

/// The descriptor dimensions and layout words of `ty` when `Gen::dyn_layout` can compute its
/// layout: arrays and records of fixed parts and arrays, every alignment a power of two.
fn dyn_layout_shape(prog: &Program, ty: yavs_ir::TyId, depth: u32) -> Option<(u32, u32)> {
    use yavs_ir::Ty;
    let (types, consts) = (&prog.types, &prog.consts);
    let fixed = |t: yavs_ir::TyId, d: &[u8]| {
        Ty::layout(types, consts, t, d)
            .ok()
            .filter(|(l, _)| l.align.max(1).is_power_of_two())
    };
    let const_bytes = |c: yavs_ir::ConstId| match consts.get(c)? {
        yavs_ir::ConstData::Bytes(b) => Some(&b[..]),
        _ => None,
    };
    if depth > 16 {
        return None;
    }
    if Ty::desc_size(types, ty)? == 0 {
        let (l, _) = fixed(ty, &[])?;
        return Some((
            0,
            if l.offsets.is_empty() {
                4
            } else {
                2 + l.offsets.len() as u32
            },
        ));
    }
    match types.get(ty)? {
        Ty::Array {
            elem,
            elem_desc,
            dims,
        } => {
            let e = match elem_desc {
                Some(c) => fixed(*elem, const_bytes(*c)?).map(|_| 0)?,
                None => dyn_layout_shape(prog, *elem, depth + 1)?.0,
            };
            if let Some(n) = types.get(*elem).and_then(Ty::elem_size)
                && !n.is_power_of_two()
            {
                return None;
            }
            Some((u32::from(*dims) + e, 4))
        }
        Ty::Record { fields } => {
            let mut n = 0;
            for f in fields {
                n += match f.desc {
                    Some(c) => fixed(f.ty, const_bytes(c)?).map(|_| 0)?,
                    None => dyn_layout_shape(prog, f.ty, depth + 1)?.0,
                };
            }
            Some((n, 2 + fields.len() as u32))
        }
        _ => None,
    }
}

fn note_site(k: usize) {
    SITES[k].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Where `handle`, read by instruction `at`, was loaded from in `at`'s block (an 8-byte `Load`,
/// its address register not written since): the frame offset the facts know, else that register
/// (`1 << 63 | r`). Only a hint of the same variable: `deref` compares the values.
fn handle_slot<V: Copy>(
    f: &Func,
    leader: &[bool],
    at: usize,
    handle: Reg,
    known: &[Option<Known<V>>],
) -> Option<u64> {
    let mut addr_written = None;
    for j in (0..at).rev() {
        let inst = &f.code[j];
        let mut defs = Vec::new();
        inst.visit(&mut |r, role, _| {
            if role == yavs_ir::Role::Def {
                defs.push(r);
            }
        });
        if defs.contains(&handle) {
            let Inst::Load {
                addr,
                w: yavs_ir::Width::B8,
                ..
            } = *inst
            else {
                return None;
            };
            if addr_written.is_some_and(|w: Vec<Reg>| w.contains(&addr)) {
                return None;
            }
            return match known.get(addr.0 as usize).copied().flatten() {
                Some(Known::Frame(o)) => Some(o),
                _ => Some(1 << 63 | u64::from(addr.0)),
            };
        }
        addr_written.get_or_insert_with(Vec::new).extend(defs);
        if leader[j] {
            return None;
        }
    }
    None
}

/// The element count and offsets of an `LCopy` whose run-time tests the constants settle: all
/// three in the range of those tests (below 2^32). Anything else stays with the general lowering.
fn lcopy_shape(n: Option<i64>, so: Option<i64>, d: Option<i64>) -> Option<(u64, u64, u64)> {
    let small = |v: i64| u64::try_from(v).ok().filter(|&v| v < 1 << 32);
    Some((small(n?)?, small(so?)?, small(d?)?))
}

/// The frame slots every `Store` of which (at 8 bytes) stores the plain address of one frame
/// offset, by slot offset, as far as registers defined once show it: a pointer loaded from such a
/// slot is probably that address (the descriptor of a variable sized at elaboration lives in the
/// frame, its pointer in a slot). A guess, never a fact: a callee or the interpreter may store
/// something else, so `Gen::host` compares the address first.
fn slot_targets(f: &Func) -> HashMap<u64, u64> {
    let mut defs = vec![0u8; f.reg_ty.len()];
    for i in &f.code {
        i.visit(&mut |r, role, _| {
            if role == yavs_ir::Role::Def
                && let Some(d) = defs.get_mut(r.0 as usize)
            {
                *d = d.saturating_add(1);
            }
        });
    }
    let mut addr: HashMap<u32, u64> = HashMap::new();
    for i in &f.code {
        if let Inst::AddrOf {
            dst,
            space: AddrSpace::Frame,
            off,
        } = *i
            && defs.get(dst.0 as usize) == Some(&1)
            && yavs_ir::frame_object_addr(f, off).is_none()
        {
            addr.insert(dst.0, u64::from(off));
        }
    }
    let mut out: HashMap<u64, Option<u64>> = HashMap::new();
    for i in &f.code {
        if let Inst::Store {
            addr: a,
            src,
            w: yavs_ir::Width::B8,
        } = *i
            && let Some(&o) = addr.get(&a.0)
        {
            let t = addr.get(&src.0).copied();
            let e = out.entry(o).or_insert(t);
            if *e != t {
                *e = None;
            }
        }
    }
    out.into_iter().filter_map(|(o, t)| Some((o, t?))).collect()
}

fn ok<T>(r: Option<T>, what: &str) -> Result<T, String> {
    r.ok_or_else(|| what.to_string())
}

/// Whether the native call `i` takes the in-place `ieee` way (`Gen::ieee_native`).
fn ieee_way(
    prog: &Program,
    f: &Func,
    i: &Inst,
    native: yavs_ir::NativeId,
    args: yavs_ir::Regs,
    dst: Option<Reg>,
) -> bool {
    native_kind(prog, f, native, args, dst).is_none()
        && uniform_regs(prog, f, native, args, dst).is_none()
        && frame_direct(prog, f, i)
        && yavs_interp::light_native(prog, f, native, args)
        && ieee_fast(prog, f, native, args, dst).is_some()
}

#[allow(clippy::too_many_arguments)]
fn gen_func(
    ctx: &mut Context,
    fctx: &mut FunctionBuilderContext,
    cfg: cranelift_codegen::isa::TargetFrontendConfig,
    prog: &Program,
    f: &Func,
    imp: Imports,
    id: FuncId,
    native: bool,
    cov: Option<(GlobalValue, &mut Vec<crate::blockcov::BlockInfo>)>,
    cold: Option<&std::collections::HashSet<u32>>,
    cheap: Option<crate::blockcov::Cheap>,
) -> Result<Vec<String>, String> {
    let mut cov = cov;
    let mut b = FunctionBuilder::new(&mut ctx.func, fctx);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    let exit = b.create_block();
    let exit_pc = b.append_block_param(exit, I32);
    b.switch_to_block(entry);
    let p = b.block_params(entry).to_vec();
    let (env, mem) = (p[0], if native { p[1] } else { p[2] });
    let pc_in = if native { p[2] } else { p[3] };
    let nregs = f.reg_ty.len() as u64;
    // A native-frame variant keeps its registers and slots on the native stack.
    let mut nat = None;
    let mut frame_hi = None;
    let regs = if native {
        let rs = b.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            (nregs * 8) as u32,
            3,
        ));
        let closed = closed_frame(prog, f, id);
        // A closed frame needs the bytes in use only.
        let size = closed
            .as_ref()
            .map_or(f.frame, |c| c.iter().map(|r| r.1 as u32).max().unwrap_or(0));
        let ss = b.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            size.max(1).next_multiple_of(8),
            3,
        ));
        let regs = b.ins().stack_addr(I64, rs, 0);
        let slots = b.ins().stack_addr(I64, ss, 0);
        let len0 = b
            .ins()
            .load(I64, MemFlagsData::trusted(), mem, MEM_TEMP_LEN as i32);
        // The length statements trim to is the one at entry, a cell only where a `NewFrame` raises it.
        let temp_base = if f.code.iter().any(|i| matches!(i, Inst::NewFrame { .. })) {
            let tcell =
                b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 8, 3));
            let cell = b.ins().stack_addr(I64, tcell, 0);
            b.ins().store(MemFlagsData::trusted(), len0, cell, 0);
            TempBase::Cell(cell)
        } else {
            TempBase::Len(len0)
        };
        // The static links of a nested function follow the frame index.
        let up = if f.parent.is_some() {
            [p[3], p[4]]
        } else {
            let none = b.ins().iconst(I64, -1);
            [none, none]
        };
        nat = Some(Nat {
            func: id.0,
            nregs,
            depth: pc_in,
            up,
            slots,
            temp_base,
            closed,
            svars: Vec::new(),
        });
        // The high half of the addresses of this frame: the frame's index with the space tag.
        let hi = b.ins().bor_imm_s(pc_in, i64::from(space::FRAME) << 29);
        frame_hi = Some(b.ins().ishl_imm_s(hi, 32));
        regs
    } else {
        // The first slot of the frame, so its offset fits a byte (`stack_regs`).
        let rs = b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 8, 3));
        b.ins().stack_store(I64, p[1], rs, 0);
        p[1]
    };
    let n = f.code.len();
    let mut leader = vec![false; n + 1];
    leader[0] = true;
    for (_, bl) in f.blocks.iter() {
        if let Some(l) = leader.get_mut(bl.start as usize) {
            *l = true;
        }
    }
    // Address spaces that hold at the start of an IR block whatever path reached it.
    let space_facts = yavs_rt::regs::spaces(prog, f, &leader);
    // Liveness (processes and native frames; frame-mode subprograms have none) and the results
    // of natives copied into an element from their words (`in_place_results`): the pc after such
    // a call stays in the call's block, with no entry (the interpreter that lands there goes on
    // to the next jump).
    // The registers a `Const` defines once are preloaded, so they hold the value everywhere
    // (lengths and counts that `cat_block` and others need to know).
    let fixed = fixed_consts(f);
    // The scalar logic assignments the interpreter runs as one op (their waveform is not made here
    // either) and those without a delay kept for one host call (`Batch`). Their `Drive` reads the
    // delay and the value from registers the skipped head and `LSet` used (#1198).
    let (scalar_drives, batched, copies) = if !native && f.kind == FuncKind::Process {
        batched_drives(prog, f, &fixed)
    } else {
        Default::default()
    };
    let reads: Vec<(u32, Reg)> = scalar_drives
        .iter()
        .flat_map(|d| [(d.drive, d.time), (d.drive, d.value)])
        .chain(copies.iter().map(|c| (c.drive, c.time)))
        .collect();
    let mut early_live = (native || f.kind == FuncKind::Process)
        .then(|| Live::new(prog, f, None, &reads))
        .flatten();
    let results = early_live.as_ref().map_or_else(HashMap::new, |l| {
        let live = |r: Reg, pc: usize| {
            l.row(pc)
                .get(r.0 as usize / 64)
                .is_none_or(|w| w >> (r.0 % 64) & 1 != 0)
        };
        let mut r = in_place_results(f, &fixed, &live);
        // Only calls that may take the in-place `ieee` way (the test of `Inst::CallNative`).
        r.retain(|&c, _| {
            let i = f.code[c as usize];
            let Inst::CallNative { native, args, dst } = i else {
                return false;
            };
            ieee_way(prog, f, &i, native, args, dst)
        });
        r
    });
    for (i, inst) in f.code.iter().enumerate() {
        if resumes(prog, f, inst) && !results.contains_key(&(i as u32)) {
            leader[i + 1] = true;
        }
    }
    // How many ways lead to each block start; a variant's block with a single way in takes what
    // its predecessor knew at the jump (its values dominate it).
    let targets = |inst: &Inst| -> Vec<usize> {
        let at = |b: yavs_ir::BlockId| f.blocks.get(b).map(|b| b.start as usize);
        match *inst {
            Inst::Br { to } => at(to).into_iter().collect(),
            Inst::CondBr { t, f: e, .. } => at(t).into_iter().chain(at(e)).collect(),
            Inst::Case { table, .. } => prog
                .cases
                .get(table)
                .map(|t| {
                    std::iter::once(t.default)
                        .chain(t.arms.iter().map(|a| a.2))
                        .filter_map(at)
                        .collect()
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    };
    let is_jump = |i: &Inst| {
        matches!(
            i,
            Inst::Br { .. }
                | Inst::CondBr { .. }
                | Inst::Case { .. }
                | Inst::Ret { .. }
                | Inst::Unreachable { .. }
        )
    };
    let mut ways = vec![0u32; n + 1];
    ways[0] = 2;
    // Block starts a jump leads to (the others are reached by falling through or entered).
    let mut jumped = vec![false; n + 1];
    for (i, inst) in f.code.iter().enumerate() {
        for t in targets(inst) {
            ways[t] += 1;
            jumped[t] = true;
        }
        if i + 1 < n && !is_jump(inst) {
            ways[i + 1] += 1;
        }
    }
    // Search loops (`yavs_interp::search_loops`) of a variant run through `yavs_rt_scan` at their
    // head; its exits jump to the loop's found and end blocks, which then have one more way in.
    let scans: HashMap<u32, yavs_interp::SearchLoop> =
        if native && std::env::var_os("YAVS_CLIFT_NO_SCAN").is_none() {
            yavs_interp::search_loops(f)
                .into_iter()
                .map(|l| (l.head, l))
                .collect()
        } else {
            HashMap::new()
        };
    for l in scans.values() {
        for b in [l.found, l.end] {
            if let Some(t) = f.blocks.get(b).map(|b| b.start as usize)
                && t < n
            {
                ways[t] += 1;
                jumped[t] = true;
            }
        }
    }
    let mut inherit: Vec<Option<Vec<Option<Known<Value>>>>> = vec![None; n + 1];
    let mut inherit_iv: Vec<Option<Vec<Option<yavs_ir::opt::Iv>>>> = vec![None; n + 1];
    // The interpreter enters a function after the constants and addresses it preloads into the
    // frame's registers (`Pre::next`): the pcs after such definitions at an entry are entries too.
    for i in 1..n {
        if native {
            break;
        }
        let preload = match f.code[i - 1] {
            Inst::Const { .. } | Inst::ConstF { .. } => true,
            Inst::AddrOf { space, .. } => !matches!(space, yavs_ir::AddrSpace::Up(_)),
            _ => false,
        };
        leader[i] |= leader[i - 1] && preload;
    }
    let bbs: Vec<Option<Block>> = (0..n)
        .map(|i| leader[i].then(|| b.create_block()))
        .collect();
    // A process's blocks no loop reaches run at most once (the declarations' initial values, what
    // comes before the first wait): no entry, so the interpreter runs them and enters this code
    // at the first jump into a loop. `YAVS_CLIFT_ONCE=0` keeps them.
    let once = if !native && f.kind == FuncKind::Process && flag("YAVS_CLIFT_ONCE", "1") != "0" {
        once_blocks(f, &leader, &targets, &is_jump)
    } else {
        vec![false; n]
    };
    // The registers each block start takes as parameters (`dispatch`).
    let mut lparams: Vec<Vec<u32>> = vec![Vec::new(); n];
    // The jumps back that poll the stop request (#737) and count the activation (#583), see
    // `Inst::Br`.
    let backs: HashSet<u32> = if !native
        && f.kind == FuncKind::Process
        && !f.flags.contains(yavs_ir::FuncFlags::MAY_SUSPEND)
    {
        yavs_interp::retreating_brs(prog, f)
            .into_iter()
            .map(|(br, _)| br)
            .collect()
    } else {
        HashSet::new()
    };
    let batch = (!batched.is_empty()).then(|| {
        let entries = b.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            16 * yavs_interp::DRIVE_BATCH as u32,
            3,
        ));
        let count = b.declare_var(I32);
        let zero = b.ins().iconst(I32, 0);
        b.def_var(count, zero);
        Batch { entries, count }
    });
    // Every way in passes the entry block.
    let spin = (!backs.is_empty()).then(|| {
        let v = b.declare_var(I64);
        let at = b
            .ins()
            .load(I64, MemFlagsData::trusted(), mem, MEM_SPIN as i32);
        let n = b.ins().load(I64, MemFlagsData::trusted(), at, 0);
        b.def_var(v, n);
        v
    });
    // Frame mode: the switch over the entries is made at the end (`dispatch`), when the registers
    // each block start takes as parameters are known.
    // One test per activation of the table every constant signal reference of the body uses:
    // no table (no kernel, elaboration) leaves at the entry, where the interpreter reports it.
    let sig_hi = f
        .code
        .iter()
        .filter_map(|i| match i {
            Inst::SigVal { sig, .. } => Some(*sig),
            _ => None,
        })
        .max()
        .filter(|_| !native);
    let dispatch = (!native).then(|| {
        let d = b.create_block();
        if let Some(hi) = sig_hi {
            let no = b.create_block();
            b.set_cold_block(no);
            let n = b
                .ins()
                .load(I64, MemFlagsData::trusted(), p[2], MEM_SIGTAB_LEN as i32);
            let ok = b
                .ins()
                .icmp_imm_s(IntCC::UnsignedGreaterThan, n, i64::from(hi));
            b.ins().brif(ok, d, &[], no, &[]);
            b.switch_to_block(no);
            b.ins().jump(exit, &[BlockArg::Value(p[3])]);
        } else {
            b.ins().jump(d, &[]);
        }
        d
    });
    let region = |b: &mut FunctionBuilder<'_>, id: u32, name: &'static str| {
        b.func.dfg.alias_regions.insert(AliasRegionData {
            user_id: id,
            description: name.into(),
        })
    };
    let (rr, gr, mr) = (
        region(&mut b, if native { 4 } else { 1 }, "regs"),
        region(&mut b, 2, "guest"),
        region(&mut b, 3, "mem"),
    );
    // The registers the interpreter starts a frame with hold the same address everywhere; the
    // register itself may be unset (`Pre::lean`: no address for a parameter's slot), so a use
    // goes by what is known, as in the LLVM tier.
    let mut base_known: Vec<Option<Known<Value>>> = vec![None; f.reg_ty.len()];
    let mut pre: Vec<Option<(AddrSpace, u32)>> = vec![None; f.reg_ty.len()];
    let mut preset = vec![false; f.reg_ty.len()];
    // What each preloaded register holds: a run of a block that never ran stores those it reads.
    let mut pdef: Vec<Option<Preload>> = vec![None; f.reg_ty.len()];
    for (r, addr, v) in preloads(f) {
        pdef[r.0 as usize] = Some((r, addr, v));
        preset[r.0 as usize] = !native;
        base_known[r.0 as usize] = match addr {
            Some((AddrSpace::Frame, off)) => Some(Known::Frame(off.into())),
            Some((AddrSpace::Const(k), off)) => Some(Known::Const(k, off.into())),
            Some((AddrSpace::Inst, off)) => Some(Known::Inst(off.into())),
            _ => None,
        };
        if let Some((sp, off)) = addr
            && native
            && addr_const(sp, off).is_some()
        {
            pre[r.0 as usize] = addr;
        }
    }
    for (r, v) in fixed.iter().enumerate() {
        if let (Some(v), None) = (v, &base_known[r]) {
            base_known[r] = Some(Known::Int(*v));
        }
    }
    let mut g = Gen {
        prog,
        known: base_known.clone(),
        iv: vec![None; f.reg_ty.len()],
        iv_next: None,
        objnew: None,
        derefs: Vec::new(),
        vmax: HashMap::new(),
        inplace: Vec::new(),
        redirect: HashMap::new(),
        results: HashMap::new(),
        resfill: None,
        fills: HashMap::new(),
        fwd: None,
        codes: Vec::new(),
        code_new: None,
        pres: Vec::new(),
        ups: [None; 2],
        pkgs: Vec::new(),
        hold_gen: None,
        frame_len: u64::from(f.frame),
        objs: f
            .locals
            .iter()
            .filter(|l| yavs_ir::is_frame_object(l))
            .map(|l| (l.slot, l.slot + l.size))
            .collect(),
        slots: None,
        rf: MemFlagsData::trusted().with_alias_region(Some(rr)),
        gf: MemFlagsData::new()
            .with_notrap()
            .with_alias_region(Some(gr)),
        mf: MemFlagsData::trusted().with_alias_region(Some(mr)),
        b,
        imp,
        env,
        regs,
        mem,
        exit,
        cache: vec![None; f.reg_ty.len()],
        slows: Vec::new(),
        stepped: Vec::new(),
        nat,
        bad: None,
        vars: Vec::new(),
        live: None,
        pre,
        frame_hi,
        fixed: fixed.clone(),
        spin,
        batch,
        preset,
        pend: vec![None; f.reg_ty.len()],
        plist: Vec::new(),
        fresh: Vec::new(),
        defer: false,
        sig_ok: sig_hi.is_some(),
        sig_max: sig_hi.unwrap_or(0),
        sigval: None,
        sigval_next: None,
        sdyn: Vec::new(),
        sdyn_new: None,
        slices: Vec::new(),
        slice_new: None,
        facts: prog
            .facts(id)
            .filter(|_| !native && f.kind == FuncKind::Process),
        pc: 0,
        keep: vec![true; f.reg_ty.len()],
        short: Vec::new(),
        snaps: HashMap::new(),
        jparams: HashMap::new(),
        nested: f.parent.is_some(),
        broken: None,
        fguess: vec![None; f.reg_ty.len()],
        fnew: None,
    };
    // Processes only: they hold the hot frame-mode code, and the analysis costs every compile.
    if g.nat.is_none() && f.kind == FuncKind::Process {
        g.live = early_live.take();
        if let Some(l) = &g.live {
            let spans = l.spans();
            for (r, k) in g.keep.iter_mut().enumerate() {
                *k = spans.get(r).is_none_or(|&s| s > MAX_SPAN);
            }
            g.short = short_defs(f, l);
        }
    }
    if g.nat.is_some() {
        g.vars = (0..f.reg_ty.len()).map(|_| g.b.declare_var(I64)).collect();
        g.live = early_live.take();
        if g.nat.as_ref().is_some_and(|n| n.closed.is_some()) {
            let sv: Vec<_> = slot_vars(f, &g.pre)
                .into_iter()
                .map(|(o, w)| (o, w, g.b.declare_var(I64)))
                .collect();
            if let Some(n) = g.nat.as_mut() {
                n.svars = sv;
            }
        }
    }
    if g.nat.is_some() {
        let ups = hold_ups(prog, f);
        g.native_entry(f, &p[if f.parent.is_some() { 5 } else { 3 }..], &ups)?;
        // The address parameters resolved at the entry hold for the whole activation.
        for (k, pa) in hold_addrs(f).iter().enumerate() {
            let r = pa.reg.0 as usize;
            if r < base_known.len() && k < g.pres.len() {
                base_known[r] = Some(Known::Param(k as u16));
                g.known[r] = base_known[r];
            }
        }
        // So are the registers of the held packages' addresses (`AddrOf` defined once).
        for (r, d) in pdef.iter().enumerate() {
            if let Some((_, Some((AddrSpace::Pkg(k), _)), _)) = d
                && let Some(&(_, idx)) = g.pkgs.iter().find(|p| p.0 == *k)
                && r < base_known.len()
            {
                base_known[r] = Some(Known::Param(idx));
                g.known[r] = base_known[r];
            }
        }
        match bbs.first().copied().flatten() {
            Some(first) => {
                g.b.ins().jump(first, &[]);
            }
            None => return Err("no code".into()),
        }
    }
    let targets_of = if g.nat.is_none() {
        slot_targets(f)
    } else {
        HashMap::new()
    };
    let block_bb = |bl: yavs_ir::BlockId| -> Result<Block, String> {
        f.blocks
            .get(bl)
            .and_then(|bl| bbs.get(bl.start as usize).copied().flatten())
            .ok_or_else(|| format!("branch to missing block {}", bl.0))
    };
    // The scalar logic assignments the interpreter runs as one op (their waveform is not made here
    // either) and the waits that name the same signals every time (`yavs_rt_wait_same`).
    let kernel_facing = !native && f.kind == FuncKind::Process;
    let static_wait = if kernel_facing {
        yavs_interp::static_wait_edge(prog, f, 1, true)
    } else {
        Vec::new()
    };
    let skipped: HashSet<u32> = scalar_drives
        .iter()
        .flat_map(|d| {
            d.head
                .into_iter()
                .chain([d.lset])
                .filter(|&p| p != u32::MAX)
        })
        .chain(copies.iter().flat_map(|c| [c.zero, c.copy]))
        .collect();
    // Element loops (`yavs_interp::elem_loops`) of a variant whose frame is registered ask
    // `yavs_rt_eloop` for all their iterations but the last at the head (#757).
    let eloops: HashMap<u32, yavs_interp::ElemLoop> =
        if g.nat.as_ref().is_some_and(|n| n.closed.is_none()) {
            yavs_interp::elem_loops(f)
                .into_iter()
                .map(|l| (l.head, l))
                .collect()
        } else {
            HashMap::new()
        };
    // `LayoutOf`s whose one word read is a call of the layout memo, and the last pc made with it.
    let fuse = fuse_layout(prog, f, &leader, &fixed, false);
    let sizes = static_sizes(prog, f, &leader);
    // Element operands of natives read where they are: their temporaries are made on the call's
    // rare way, whose slow paths step (frame mode) or leave (a native frame) at their own pcs,
    // which `in_place_operands` makes safe; the window holds no other entry of this code.
    let live_at = |r: Reg, pc: usize| {
        g.live.as_ref().is_none_or(|l| {
            l.row(pc)
                .get(r.0 as usize / 64)
                .is_none_or(|w| w >> (r.0 % 64) & 1 != 0)
        })
    };
    let inplace: HashMap<u32, Vec<InPlace>> = in_place_operands(f, &fixed, &live_at, !native)
        .into_iter()
        .filter(|(c, ops)| {
            let first = ops.iter().map(|o| o.alloc).min().unwrap_or(*c);
            (first..=*c).all(|p| {
                (p == first || bbs[p as usize].is_none())
                    && !eloops.contains_key(&p)
                    && !scans.contains_key(&p)
            })
        })
        .collect();
    for (&c, ops) in &inplace {
        let first = ops.iter().map(|o| o.alloc).min().unwrap_or(c);
        g.redirect.extend((first + 1..=c).map(|p| (p, first)));
    }
    let deferred: HashSet<u32> = inplace
        .values()
        .flatten()
        .flat_map(|o| [o.alloc, o.copy])
        .collect();
    // Results of natives copied into an element from the words the in-place way computed.
    g.results = results
        .into_iter()
        .filter(|(_, r)| {
            (r.load..=r.copy).all(|p| {
                bbs[p as usize].is_none()
                    && !eloops.contains_key(&p)
                    && !scans.contains_key(&p)
                    && !deferred.contains(&p)
                    && !skipped.contains(&p)
            })
        })
        .collect();
    // Multiplications by a constant that only feed the `Index` after them (`index_muls`): one test
    // of the operand, and that `Index` tests the sum only (`fused_mul`, its pc).
    let imuls = index_muls(f, &fixed);
    let mut fused_mul: Option<usize> = None;
    let mut tight_mul: Option<u64> = None;
    let mut fused_to: Option<usize> = None;
    let always: Vec<usize> = (0..base_known.len())
        .filter(|&r| base_known[r].is_some())
        .collect();
    let cov_region = cov.as_ref().map(|_| {
        g.b.func.dfg.alias_regions.insert(AliasRegionData {
            user_id: 5,
            description: "cov".into(),
        })
    });
    let mut open = false;
    let mut prev = None;
    // `YAVS_CLIFT_CHEAP`: the block being made never ran; frame code steps its instructions up to
    // `run_to` in one host call.
    let (mut cheap_now, mut nth, mut run_to) = (false, 0usize, 0usize);
    let ends_run = |i: &Inst| {
        matches!(
            i,
            Inst::Br { .. }
                | Inst::CondBr { .. }
                | Inst::Case { .. }
                | Inst::Ret { .. }
                | Inst::Unreachable { .. }
        )
    };
    for (i, &inst) in f.code.iter().enumerate() {
        let pc = i as u32;
        if bbs[i].is_some() {
            // A native frame's first block stays: `all` would leave every call at once.
            cheap_now = cheap.as_ref().is_some_and(|c| c.has(pc, nth)) && !(native && nth == 0);
            nth += 1;
        }
        if srcmap() {
            g.b.set_srcloc(ir::SourceLoc::new(pc + 1));
        }
        if let Some(p) = prev.replace(inst) {
            if open && !holds_over(&p) {
                g.hold_recheck();
            }
            let defs = yavs_interp::inst_regs(f, &p).1;
            g.codes.retain(|c| !defs.contains(c));
            g.codes.extend(g.code_new.take());
            track(&mut g.known, &fixed, f, &p);
            g.iv_track(f, &p);
            // `track` forgets the register after a definition too (a signal reference is two):
            // what holds everywhere stays known.
            for &r in &always {
                if g.known[r].is_none() {
                    g.known[r] = base_known[r];
                }
            }
            // The objects found stay valid up to an instruction that may free or move one (a jump
            // does neither).
            if !keeps_objects(&p)
                && !matches!(p, Inst::Br { .. } | Inst::CondBr { .. } | Inst::Case { .. })
            {
                g.objnew = None;
                for k in g.known.iter_mut().flatten() {
                    if let Known::Heap(o) = k {
                        *o = None;
                    }
                }
            }
            // A guess lapses where its register is defined again.
            for d in yavs_interp::inst_regs(f, &p).1 {
                if let Some(x) = g.fguess.get_mut(d.0 as usize) {
                    *x = None;
                }
            }
            if let Some((r, t)) = g.fnew.take() {
                g.fguess[r.0 as usize] = Some(t);
            }
            // So does what a register says about a signal.
            let defs = yavs_interp::inst_regs(f, &p).1;
            g.sdyn
                .retain(|s| !defs.iter().any(|d| d.0 == s.dst.0 || d.0 == s.dst.0 + 1));
            g.sdyn.extend(g.sdyn_new.take());
            g.slices
                .retain(|s| !defs.iter().any(|d| d.0 == s.0.0 || d.0 == s.0.0 + 1));
            g.slices.extend(g.slice_new.take());
            for e in &mut g.derefs {
                if e.reg.is_some_and(|r| defs.contains(&r)) {
                    e.reg = None;
                }
            }
            if let Some((r, o)) = g.objnew.take()
                && let Some(k) = g.known.get_mut(r.0 as usize)
            {
                *k = Some(Known::Heap(Some(o)));
            }
        }
        if leader[i] {
            g.codes.clear();
            // The single way in: the fall-through keeps what is known, a jump brings it (one that
            // comes from further down the code, not yet seen, brings nothing).
            let single = native && ways[i] == 1;
            let fall = i > 0 && !is_jump(&f.code[i - 1]);
            let brought = inherit[i].take().filter(|_| single);
            let iv_brought = inherit_iv[i].take().filter(|_| single);
            // Frame mode: a block start no jump leads to is reached from the instruction before it
            // only (compiled or interpreted), so what holds of the values there holds here.
            let kept = !native && fall && !jumped[i];
            if kept {
                for k in g.known.iter_mut().flatten() {
                    if let Known::Heap(o) = k {
                        *o = None;
                    }
                }
            }
            if !(single && fall) && !kept {
                // A guess is tested where it is used, so the fall-through's guesses hold on
                // every way in (a call's result after the entry that follows the call).
                let guesses: Vec<(usize, Known<Value>)> = if fall && !native {
                    g.known
                        .iter()
                        .enumerate()
                        .filter_map(|(r, k)| match k {
                            Some(k @ (Known::LikelyTemp | Known::LikelyHeap)) => Some((r, *k)),
                            _ => None,
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                match iv_brought {
                    Some(k) => g.iv = k,
                    None => g.iv.fill(None),
                }
                match brought {
                    Some(k) => g.known = k,
                    None => {
                        g.known.clone_from(&base_known);
                        for &(r, sp) in space_facts.as_ref().map_or(&[][..], |v| &v[i][..]) {
                            if let Some(x) = g.known.get_mut(r as usize)
                                && x.is_none()
                            {
                                *x = Some(match sp {
                                    yavs_rt::regs::Sp::Inst => Known::InstAny,
                                    yavs_rt::regs::Sp::Temp => Known::Temp,
                                    yavs_rt::regs::Sp::Heap => Known::Heap(None),
                                    yavs_rt::regs::Sp::Likely => Known::LikelyHeap,
                                });
                            }
                        }
                    }
                }
                for (r, k) in guesses {
                    if g.known[r].is_none() {
                        g.known[r] = Some(k);
                    }
                }
            }
        }
        // A native frame leaves at the start of a block that never ran: nothing else of it is made.
        if native && cheap_now && bbs[i].is_none() {
            continue;
        }
        if native && !cheap_now {
            for t in targets(&inst) {
                // Through blocks of a lone jump too, which may be made after the block they lead to.
                let mut t = t;
                for _ in 0..8 {
                    if ways[t] != 1 {
                        break;
                    }
                    inherit[t] = Some(g.known.clone());
                    inherit_iv[t] = Some(g.iv.clone());
                    match f.code.get(t) {
                        Some(Inst::Br { .. }) if leader[t] => match targets(&f.code[t])[..] {
                            [u] => t = u,
                            _ => break,
                        },
                        _ => break,
                    }
                }
            }
        }
        g.settle();
        if let Some(bb) = bbs[i] {
            let mut carried = Vec::new();
            if open {
                if g.nat.is_none() && g.live.is_some() && !jumped[i] {
                    // Reached by falling through and entered by the interpreter only otherwise: the
                    // values in hand that are live go in as block parameters, the entry loads them
                    // from the frame (`dispatch`).
                    let rs: Vec<(u32, Value, bool)> = (0..g.cache.len())
                        .filter(|&r| !g.preset[r] && g.live_at(pc, r))
                        .filter_map(|r| Some((r as u32, g.cache[r]?, g.pend[r].is_some())))
                        .collect();
                    let args: Vec<BlockArg> = rs.iter().map(|x| BlockArg::Value(x.1)).collect();
                    g.b.ins().jump(bb, &args);
                    for &(r, _, dirty) in &rs {
                        let v = g.b.append_block_param(bb, I64);
                        carried.push((r, v, dirty));
                    }
                    lparams[i] = rs.iter().map(|x| x.0).collect();
                } else {
                    g.spill(pc);
                    g.b.ins().jump(bb, &[]);
                }
            }
            g.b.switch_to_block(bb);
            if cold.is_some_and(|c| c.contains(&pc)) || cheap_now {
                g.b.set_cold_block(bb);
            }
            if let Some((gv, blocks)) = cov.as_mut() {
                // One byte store per lowered block entry (`blockcov.rs`).
                let flags = MemFlagsData::new()
                    .with_notrap()
                    .with_alias_region(cov_region);
                let ir = f
                    .blocks
                    .iter()
                    .find(|(_, bl)| bl.start == pc)
                    .map(|(b, _)| b.0);
                let at = g.b.ins().symbol_value(I64, *gv);
                let one = g.b.ins().iconst(I8, 1);
                g.b.ins().store(flags, one, at, blocks.len() as i32);
                blocks.push((pc, ir));
            }
            g.drop_pend();
            g.clear();
            g.sdyn.clear();
            g.slices.clear();
            for (r, v, dirty) in carried {
                g.cache[r as usize] = Some(v);
                if dirty {
                    g.pend[r as usize] = Some(v);
                    g.plist.push(r);
                }
            }
            open = true;
        } else if !open {
            // Dead code after a terminator: a block of its own, never entered.
            let bb = g.b.create_block();
            g.b.switch_to_block(bb);
            g.clear();
            open = true;
        }
        // Deferred stores pass the quiet instructions; the others find the frame as the
        // interpreter would.
        g.pc = pc;
        g.sigval = g.sigval_next.take().filter(|_| bbs[i].is_none());
        if cheap_now && native {
            g.leave_at(pc);
            open = false;
            continue;
        }
        if cheap_now && i < run_to {
            continue;
        }
        if cheap_now && !ends_run(&inst) {
            // Everything up to the jump or the next block start, as the interpreter does it; no
            // fusion reaches past a block start, so none is split.
            let end = (i + 1..n)
                .find(|&j| bbs[j].is_some() || leader[j] || ends_run(&f.code[j]))
                .unwrap_or(n);
            if g.batch.is_some() {
                g.batch_flush();
            }
            // Compiled code never stores what the interpreter preloads, and the interpreter does
            // not preload everything (a parameter's slot address): the run gets what it reads.
            let mut done = vec![false; f.reg_ty.len()];
            for j in i..end {
                let (uses, defs) = yavs_interp::inst_regs(f, &f.code[j]);
                for u in uses {
                    let k = u.0 as usize;
                    if let Some(Some((_, addr, val))) = pdef.get(k).copied()
                        && g.preset[k]
                        && !done[k]
                    {
                        done[k] = true;
                        let v = match addr {
                            Some((sp, off)) => {
                                let a = ok(addr_const(sp, off), "preload")?;
                                g.addr_value(f, sp, off, a)
                            }
                            None => g.c64(val),
                        };
                        g.b.ins().store(g.rf, v, g.regs, u.0 as i32 * 8);
                    }
                }
                for d in defs {
                    if let Some(x) = done.get_mut(d.0 as usize) {
                        *x = true;
                    }
                }
            }
            let steps = ok(g.imp.steps, "cheap block without yavs_rt_steps")?;
            let (p, k) = (g.c32(pc), g.c32((end - i) as u32));
            g.call_go(steps, &[p, k], true);
            g.known.clone_from(&base_known);
            g.iv.fill(None);
            g.objnew = None;
            run_to = end;
            continue;
        }
        let fixed = match inst {
            Inst::SigReadScalar { sig, .. } => g
                .sigval
                .filter(|sv| sv.dst == sig && sv.len == 1 && sv.off <= i64::from(i32::MAX / 2)),
            _ => None,
        };
        let inline_read = match inst {
            Inst::SigReadScalar { sig, .. } => g.sig_read_inline(sig),
            _ => false,
        };
        // A vector read calls only memory helpers, except a length that leaves to `signal`.
        let vec_read = match inst {
            Inst::SigRead { sig, .. } => g
                .kint(Reg(sig.0 + 1))
                .is_none_or(|l| (1..=i64::from(u32::MAX)).contains(&l)),
            _ => false,
        };
        // A `std_ulogic` table native steps only on its slow path, as a `Pos` does.
        let table = matches!(
            inst,
            Inst::CallNative { native, args, dst }
                if matches!(native_kind(prog, f, native, args, dst), Some(NativeKind::Table(..)))
        );
        // An operand temporary of an in-place native (`deferred`) is stepped from the frame on the
        // call's rare way, after the call's spill: its operands are stored at its own pc.
        g.defer = g.nat.is_none()
            && g.live.is_some()
            && !deferred.contains(&pc)
            && (quiet(&inst) || fixed.is_some() || inline_read || vec_read || table)
            && (g.batch.is_none() || batch_pure(prog, f, &inst));
        if g.nat.is_none() && !g.defer {
            // A branch only reads its condition: stored only if a block it leads to reads it too.
            if let Inst::CondBr { c: r, .. } | Inst::Case { v: r, .. } = inst
                && !targets(&inst)
                    .iter()
                    .any(|&t| g.live_at(t as u32, r.0 as usize))
            {
                g.pend[r.0 as usize] = None;
            }
            // The `Drive` of a fused copy stands for its `Copy` too: the waveform made on its slow
            // ways and the interpreter entered at the `Copy` read what the `Copy` reads.
            let at = copies.iter().find(|c| c.drive == pc).map_or(pc, |c| c.copy);
            g.spill(at);
        }
        if let Some(l) = eloops.get(&pc) {
            g.eloop(l)?;
        }
        if let Some(l) = scans.get(&pc) {
            g.scan(l, block_bb(l.found)?, block_bb(l.end)?);
        }
        if g.batch.is_some() && !batched.contains(&pc) && !batch_pure(prog, f, &inst) {
            g.batch_flush();
        }
        // Made by the `LayoutOf` before it (`fuse`).
        if let Some(last) = fused_to
            && i <= last
        {
            if i == last {
                fused_to = None;
            }
            continue;
        }
        if let Inst::Ret { v } = inst {
            if g.nat.is_some() {
                let val = match v {
                    Some(r) => g.ld(r),
                    None => g.c64(0),
                };
                g.b.ins().return_(&[val]);
            } else {
                g.leave_at(pc);
            }
            open = false;
            continue;
        }
        if g.nat.is_some() && matches!(inst, Inst::Unreachable { .. }) {
            // The interpreter reports it, with the frame materialised.
            g.leave_at(pc);
            open = false;
            continue;
        }
        if let Inst::Load {
            dst,
            addr,
            w: yavs_ir::Width::B8,
        } = inst
            && let Some(t) = g.frame_of(addr).and_then(|o| targets_of.get(&o))
        {
            g.fnew = Some((dst, *t));
        }
        // (Every arm of an `LCopy` of 1 to 64 elements takes the words.)
        debug_assert!(g.fwd.is_none(), "result words not taken, pc {pc}");
        if let Some(r) = g.resfill.take_if(|r| r.copy == pc) {
            g.fwd = Some(r.words);
        }
        match inst {
            _ if skipped.contains(&pc) || deferred.contains(&pc) => {}
            Inst::Load { dst, .. } if let Some(r) = g.resfill.as_ref().filter(|r| r.load == pc) => {
                let v = r.p;
                g.st(dst, v)
            }
            Inst::Drive { .. } if let Some(d) = scalar_drives.iter().find(|d| d.drive == pc) => {
                if batched.contains(&pc) && g.batch.is_some() {
                    g.drive_kept(pc, d)
                } else {
                    g.drive_bit(pc, d)
                }
            }
            Inst::Drive { .. } if let Some(c) = copies.iter().find(|c| c.drive == pc) => {
                g.drive_copy(f, c)?
            }
            Inst::Const { dst, v } => {
                let x = g.c64(v);
                g.st(dst, x)
            }
            Inst::ConstF { dst, v } => {
                let x = g.c64(v.to_bits() as i64);
                g.st(dst, x)
            }
            Inst::Move { dst, src } => {
                let x = g.ld(src);
                g.st(dst, x)
            }
            Inst::Bin {
                op: IntOp::Mul,
                dst,
                ..
            } if let Some((r, m)) = imuls[i]
                && matches!(f.code.get(i + 1), Some(Inst::Index { stride: 1, .. }))
                && !leader[i + 1] =>
            {
                // The operand is at most `max`, or the interpreter multiplies and indexes; the
                // product is then under 2^32. With the base's offset a constant, the bound covers
                // the sum too and the `Index` has no test (`tight_mul`).
                let c = match f.code[i + 1] {
                    Inst::Index { base, .. } if base != dst => g.index_base_const(base),
                    _ => None,
                };
                let max = c.map_or(0xffff_ffff, |c| IDX_LIMIT - c);
                let x = g.ld(r);
                let bad =
                    g.b.ins()
                        .icmp_imm_s(IntCC::UnsignedGreaterThan, x, (max / m) as i64);
                g.exit_if(bad, pc);
                let v = g.b.ins().imul_imm_s(x, m as i64);
                g.st(dst, v);
                fused_mul = Some(i + 1);
                tight_mul = c;
            }
            Inst::Bin { op, dst, a, b } => {
                let (x, y) = (g.ld(a), g.ld(b));
                let v = if g.no_overflow(op, a, b) {
                    Some(g.int_op_exact(op, x, y))
                } else {
                    g.int_op(op, x, y, pc)
                };
                match v {
                    Some(v) => g.st(dst, v),
                    None => g.step(pc, &inst),
                }
            }
            Inst::BinRange {
                op,
                dst,
                a,
                b,
                lo,
                hi,
                ..
            } => {
                let (x, y) = (g.ld(a), g.ld(b));
                let (l, h) = (g.ld(lo), g.ld(hi));
                let bounds = g.const_of(l).zip(g.const_of(h));
                // A product by a positive constant within constant bounds: the range of the
                // other operand, tested before the multiplication, which then cannot overflow
                // (a product outside `i64` is outside the bounds too).
                let by = match (g.const_of(x), g.const_of(y)) {
                    (_, Some(c)) if c > 0 => Some((x, c)),
                    (Some(c), _) if c > 0 => Some((y, c)),
                    _ => None,
                };
                // (Within `i64`: the bounds divided by at least 1. No operand fits an empty range:
                // the general form, which always leaves.)
                let range = |(lv, hv): (i64, i64), c: i64| {
                    let (c, l, h) = (i128::from(c), i128::from(lv), i128::from(hv));
                    let (ml, mh) = (-(-l).div_euclid(c), h.div_euclid(c));
                    (ml <= mh).then_some((ml as i64, mh as i64))
                };
                if op == IntOp::Mul
                    && let (Some(bs), Some((m, c))) = (bounds, by)
                    && let Some((ml, mh)) = range(bs, c)
                {
                    note_site(7);
                    let (lc, hc) = (g.c64(ml), g.c64(mh));
                    g.range_exit(m, lc, hc, pc);
                    let v = g.b.ins().imul_imm_s(m, c);
                    g.st(dst, v);
                    continue;
                }
                let v = if g.no_overflow(op, a, b) {
                    Some(g.int_op_exact(op, x, y))
                } else {
                    g.int_op_in(op, x, y, pc, bounds)
                };
                match v {
                    Some(v) => {
                        g.range_exit(v, l, h, pc);
                        g.st(dst, v);
                    }
                    // (`**` on a native frame, as the other generator.)
                    None if g.nat.is_some() && yavs_rt::count_rule_on() && xstep_wide(f, &inst) => {
                        g.native_step(pc, &inst, f)
                    }
                    None => g.step(pc, &inst),
                }
            }
            Inst::Select { dst, c, a, b } => {
                let (cv, x, y) = (g.ld(c), g.ld(a), g.ld(b));
                let nz = g.b.ins().icmp_imm_s(IntCC::NotEqual, cv, 0);
                let v = g.b.ins().select(nz, x, y);
                g.st(dst, v);
            }
            Inst::Un { op, dst, a } => {
                let x = g.ld(a);
                let min = g.b.ins().icmp_imm_s(IntCC::Equal, x, i64::MIN);
                g.exit_if(min, pc);
                let neg = g.b.ins().ineg(x);
                let v = match op {
                    IntUnOp::Neg => neg,
                    IntUnOp::Abs => {
                        let lt = g.b.ins().icmp_imm_s(IntCC::SignedLessThan, x, 0);
                        g.b.ins().select(lt, neg, x)
                    }
                };
                g.st(dst, v);
            }
            Inst::FBin { op, dst, a, b } => {
                let (x, y) = (g.ldf(a), g.ldf(b));
                let v = match op {
                    FOp::Add => g.b.ins().fadd(x, y),
                    FOp::Sub => g.b.ins().fsub(x, y),
                    FOp::Mul => g.b.ins().fmul(x, y),
                    FOp::Div => {
                        let zero = g.b.ins().f64const(0.0);
                        let z = g.b.ins().fcmp(FloatCC::Equal, y, zero);
                        g.exit_if(z, pc);
                        g.b.ins().fdiv(x, y)
                    }
                    FOp::PowI | FOp::Pow => {
                        let k = if op == FOp::PowI {
                            yavs_interp::ARITH_FPOWI
                        } else {
                            yavs_interp::ARITH_FPOW
                        };
                        let (xa, ya) = (g.ld(a), g.ld(b));
                        let bits = g.arith(k, xa, ya, pc);
                        g.b.ins().bitcast(F64, MemFlagsData::new(), bits)
                    }
                };
                // Not finite: |v| is not below infinity (NaN compares false).
                let abs = g.b.ins().fabs(v);
                let inf = g.b.ins().f64const(f64::INFINITY);
                let fin =
                    g.b.ins()
                        .fcmp(FloatCC::UnorderedOrGreaterThanOrEqual, abs, inf);
                g.exit_if(fin, pc);
                g.stf(dst, v);
            }
            Inst::FUn { op, dst, a } => {
                let x = g.ldf(a);
                let v = match op {
                    FUnOp::Neg => g.b.ins().fneg(x),
                    FUnOp::Abs => g.b.ins().fabs(x),
                };
                g.stf(dst, v);
            }
            Inst::IToF { dst, src } => {
                let x = g.ld(src);
                let v = g.b.ins().fcvt_from_sint(F64, x);
                g.stf(dst, v);
            }
            Inst::FToI { dst, src } => {
                let v = g.f_to_i(src, pc);
                g.st(dst, v);
            }
            Inst::FToIRange {
                dst, src, lo, hi, ..
            } => {
                let v = g.f_to_i(src, pc);
                let (l, h) = (g.ld(lo), g.ld(hi));
                g.range_exit(v, l, h, pc);
                g.st(dst, v);
            }
            Inst::Cmp { op, dst, a, b } => {
                let cc = match op {
                    CmpOp::Eq => IntCC::Equal,
                    CmpOp::Ne => IntCC::NotEqual,
                    CmpOp::Lt => IntCC::SignedLessThan,
                    CmpOp::Le => IntCC::SignedLessThanOrEqual,
                    CmpOp::Gt => IntCC::SignedGreaterThan,
                    CmpOp::Ge => IntCC::SignedGreaterThanOrEqual,
                };
                let (x, y) = (g.ld(a), g.ld(b));
                let v = g.b.ins().icmp(cc, x, y);
                let v = g.b.ins().uextend(I64, v);
                g.st(dst, v);
            }
            Inst::FCmp { op, dst, a, b } => {
                // Ordered: every comparison with a NaN is false, as `partial_cmp`.
                let cc = match op {
                    CmpOp::Eq => FloatCC::Equal,
                    CmpOp::Ne => FloatCC::OrderedNotEqual,
                    CmpOp::Lt => FloatCC::LessThan,
                    CmpOp::Le => FloatCC::LessThanOrEqual,
                    CmpOp::Gt => FloatCC::GreaterThan,
                    CmpOp::Ge => FloatCC::GreaterThanOrEqual,
                };
                let (x, y) = (g.ldf(a), g.ldf(b));
                let v = g.b.ins().fcmp(cc, x, y);
                let v = g.b.ins().uextend(I64, v);
                g.st(dst, v);
            }
            Inst::Bool { op, dst, a, b } => {
                let x = g.ld(a);
                let x = g.b.ins().icmp_imm_s(IntCC::NotEqual, x, 0);
                let v = if op == BoolOp::Not {
                    g.b.ins().bxor_imm_s(x, 1)
                } else {
                    let y = g.ld(b);
                    let y = g.b.ins().icmp_imm_s(IntCC::NotEqual, y, 0);
                    match op {
                        BoolOp::And => g.b.ins().band(x, y),
                        BoolOp::Or => g.b.ins().bor(x, y),
                        _ => g.b.ins().bxor(x, y),
                    }
                };
                let v = g.b.ins().uextend(I64, v);
                g.st(dst, v);
            }
            Inst::Check {
                kind, v, lo, hi, ..
            } => {
                let x = g.ld(v);
                match kind {
                    CheckKind::Range | CheckKind::Index | CheckKind::IndexDown => {
                        let (l, h) = (g.ld(lo), g.ld(hi));
                        g.range_exit(x, l, h, pc)
                    }
                    CheckKind::Length => {
                        let l = g.ld(lo);
                        let ne = g.b.ins().icmp(IntCC::NotEqual, x, l);
                        g.exit_if(ne, pc);
                    }
                    CheckKind::Null => {
                        let z = g.b.ins().icmp_imm_s(IntCC::Equal, x, 0);
                        g.exit_if(z, pc);
                    }
                }
            }
            Inst::FCheck { v, lo, hi, .. } => {
                let (x, l, h) = (g.ldf(v), g.ldf(lo), g.ldf(hi));
                // !(l <= x && x <= h), NaN included.
                let a = g.b.ins().fcmp(FloatCC::UnorderedOrGreaterThan, l, x);
                let c = g.b.ins().fcmp(FloatCC::UnorderedOrGreaterThan, x, h);
                let bad = g.b.ins().bor(a, c);
                g.exit_if(bad, pc);
            }
            Inst::Index {
                dst,
                base,
                pos,
                stride,
            } => {
                // Address offset in the low 32 bits; anything over 4 GiB is the interpreter's
                // error. With the sum under 2^32 the high half is untouched: the result is the
                // base plus the offset.
                let a = g.ld(base);
                let base_obj = match g.known.get(base.0 as usize) {
                    Some(Some(Known::Heap(Some(o)))) => Some(*o),
                    _ => None,
                };
                // The base's offset when it is a constant, else a bound an `Index` before
                // tested (`vmax`).
                let c_base = g.index_base_const(base);
                let base_max = c_base.or_else(|| {
                    base_obj
                        .filter(|_| !no_proofs())
                        .and_then(|o| g.vmax.get(&o.off).copied())
                });
                // The offset of the base in its 4 GiB window.
                let lo_of = |g: &mut Gen| match (base_obj, c_base) {
                    (Some(_), Some(c)) => g.c64(c as i64),
                    (Some(o), None) => o.off,
                    (None, _) => g.lo32(a),
                };
                let mut sum_out = None;
                let v = match g.kint(pos) {
                    Some(p) => match (p as u64).checked_mul(u64::from(stride)) {
                        Some(off) if off <= 0xffff_ffff => {
                            match base_max.filter(|m| m + off <= 0xffff_ffff) {
                                Some(m) => {
                                    if base_obj.is_some() {
                                        let sum = match c_base {
                                            Some(c) => g.c64((c + off) as i64),
                                            None => {
                                                let lo = lo_of(&mut g);
                                                g.b.ins().iadd_imm_s(lo, off as i64)
                                            }
                                        };
                                        g.vmax.insert(sum, m + off);
                                        sum_out = Some(sum);
                                    }
                                }
                                None => {
                                    let lo = lo_of(&mut g);
                                    let sum = g.b.ins().iadd_imm_s(lo, off as i64);
                                    let big = g.b.ins().ushr_imm_s(sum, 32);
                                    g.exit_if(big, pc);
                                    sum_out = Some(sum);
                                }
                            }
                            g.b.ins().iadd_imm_s(a, off as i64)
                        }
                        // Always the interpreter's error.
                        _ => {
                            g.leave_at(pc);
                            let dead = g.b.create_block();
                            g.start(dead);
                            a
                        }
                    },
                    None => {
                        let p = g.ld(pos);
                        if stride == 0 {
                            sum_out = base_obj.map(|o| o.off);
                            a
                        } else {
                            let off = if stride == 1 {
                                p
                            } else {
                                g.b.ins().imul_imm_s(p, i64::from(stride))
                            };
                            if let Some(c) = c_base.filter(|&c| c <= IDX_LIMIT) {
                                // One unsigned test of the position bounds the sum below
                                // `IDX_LIMIT` (the interpreter takes anything above, as it
                                // takes a sum of 2^32 and up), so constant offsets past it need
                                // no test; a multiplication before tested it already.
                                let pmax = (IDX_LIMIT - c) / u64::from(stride);
                                let (lo, hi) = g.iv_of(pos);
                                let proved = !no_proofs() && lo >= 0 && hi as u64 <= pmax;
                                if !proved && !(fused_mul == Some(i) && tight_mul == Some(c)) {
                                    let bad = g.b.ins().icmp_imm_s(
                                        IntCC::UnsignedGreaterThan,
                                        p,
                                        pmax as i64,
                                    );
                                    g.exit_if(bad, pc);
                                }
                                let sum = g.b.ins().iadd_imm_s(off, c as i64);
                                g.vmax.insert(sum, IDX_LIMIT);
                                sum_out = Some(sum);
                            } else {
                                // Both under 2^32 (the position and the stride are): no wrap.
                                let lo = lo_of(&mut g);
                                let sum = g.b.ins().iadd(lo, off);
                                // A position the multiplication before tested is under 2^32.
                                let wide = if fused_mul == Some(i) {
                                    sum
                                } else {
                                    g.b.ins().bor(p, sum)
                                };
                                let big = g.b.ins().ushr_imm_s(wide, 32);
                                g.exit_if(big, pc);
                                sum_out = Some(sum);
                            }
                            g.b.ins().iadd(a, off)
                        }
                    }
                };
                if let (Some(o), Some(sum)) = (base_obj, sum_out) {
                    g.objnew = Some((dst, ObjRef { off: sum, ..o }));
                }
                g.st(dst, v);
            }
            Inst::AddrOf { dst, space, off } => match addr_const(space, off) {
                Some(a) => {
                    let v = g.addr_value(f, space, off, a);
                    g.st(dst, v)
                }
                None => match space {
                    // A held frame's static link was tested at the entry.
                    AddrSpace::Up(d @ 1..=2)
                        if g.nat.is_some() && g.ups[usize::from(d - 1)].is_some() =>
                    {
                        let hi = g
                            .nat
                            .as_ref()
                            .map(|n| n.up[usize::from(d - 1)])
                            .expect("nat");
                        let hi = g.b.ins().ishl_imm_s(hi, 32);
                        let v = g.b.ins().bor_imm_s(hi, i64::from(off));
                        g.st(dst, v);
                    }
                    AddrSpace::Up(d @ 1..=2) => {
                        let (slow, join) = g.slow_path(pc, &inst);
                        let hi = match &g.nat {
                            Some(n) => n.up[usize::from(d - 1)],
                            None => g.mem_ld(MEM_UP + 8 * u64::from(d - 1)),
                        };
                        let okc = g.b.ins().icmp_imm_s(IntCC::NotEqual, hi, -1);
                        g.guard(okc, slow);
                        let hi = g.b.ins().ishl_imm_s(hi, 32);
                        let v = g.b.ins().bor_imm_s(hi, i64::from(off));
                        g.st(dst, v);
                        g.join(join);
                    }
                    _ => g.step(pc, &inst),
                },
            },
            Inst::Stmt => {
                let (slow, join) = g.slow_path(pc, &inst);
                // The host's own function drops the recorded temporaries.
                if let Some(sl) = g.slows.last_mut() {
                    sl.endstmt = true;
                }
                let roots = g.mem_ld(MEM_TEMP_ROOTS);
                let z = g.b.ins().icmp_imm_s(IntCC::Equal, roots, 0);
                g.guard(z, slow);
                let len = g.mem_ld(MEM_TEMP_LEN);
                let base = match &g.nat {
                    Some(_) => g.nat_temp_base(),
                    None => g.mem_ld(MEM_TEMP_BASE),
                };
                // The length cut back to the base, as a store with no branch: a branch over the
                // store was a taken branch site at every statement.
                let cut = g.b.ins().umin(len, base);
                g.mem_st(MEM_TEMP_LEN, cut);
                g.join(join);
                // A `wait until <edge>` short-cuts only where the edge trigger resumed the
                // activation (`WAIT_SAME_EDGE`, #772).
                if let Some(&(_, at, edge)) = static_wait.iter().find(|w| w.0 == i) {
                    g.wait_same(at as u32, edge);
                }
            }
            Inst::Deref { dst, handle, .. } => {
                let slot = handle_slot(f, &leader, i, handle, &g.known);
                g.deref(pc, &inst, dst, handle, slot)
            }
            Inst::Cat {
                dst,
                n,
                m,
                parts,
                scalars,
                bias,
                logic: true,
                ..
            } => {
                let rs = ok(f.regs(parts), "operand list out of range")?;
                if !g.cat_block(pc, &inst, dst, n, m, rs, scalars, bias)
                    && !g.cat_dyn(pc, &inst, f, dst, n, m, rs, scalars, bias)
                {
                    if g.nat.is_some() && xstep_wide(f, &inst) {
                        g.native_step(pc, &inst, f)
                    } else {
                        g.step(pc, &inst)
                    }
                }
            }
            Inst::Cat {
                dst,
                n,
                m,
                parts,
                scalars,
                logic: false,
                w,
                ..
            } => {
                let rs = ok(f.regs(parts), "operand list out of range")?;
                // (Frame-mode code keeps its `yavs_rt_signal`: the call costs more code than it
                // saves there.)
                if !(g.nat.is_some() && g.cat_bytes(pc, &inst, f, dst, n, m, rs, scalars, w)) {
                    if g.nat.is_some() && xstep_wide(f, &inst) {
                        g.native_step(pc, &inst, f)
                    } else {
                        g.step(pc, &inst)
                    }
                }
            }
            Inst::TempRoot { addr, desc, ty } => g.temp_root(prog, pc, &inst, addr, desc, ty)?,
            Inst::Alloc { dst, size } => {
                let (slow, join) = g.slow_path(pc, &inst);
                let sz = g.ld(size);
                // (No zeroing where the read that follows writes every byte.)
                let zero = !g
                    .kint(size)
                    .and_then(|k| u32::try_from(k).ok())
                    .is_some_and(|k| g.read_covers(f.code.get(i + 1), dst, k));
                let (a, _) = g.temp_alloc_z(sz, slow, zero);
                g.st(dst, a);
                g.join(join);
            }
            Inst::LayoutOf { ty, desc, .. } if let Some(fu) = fuse[i] => {
                g.layout_word(prog, pc, ty, desc, fu);
                fused_to = Some(fu.last);
            }
            // Only the size is read: its word in the register, no layout in memory.
            Inst::LayoutOf { ty, desc, .. }
                if let (Some(d), Some(sl)) = (sizes[i], static_layout(prog, ty)) =>
            {
                // (A failed test leaves at this pc: the interpreter makes the layout and the load.)
                let (out, go) = (g.b.create_block(), g.b.create_block());
                g.b.set_cold_block(out);
                let words = g.layout_words(&sl, desc, out);
                g.b.ins().jump(go, &[]);
                g.b.switch_to_block(out);
                g.leave_at(pc);
                g.b.switch_to_block(go);
                g.st(d, words[0]);
                fused_to = Some(i + 1);
            }
            Inst::LayoutOf { dst, ty, desc, .. } => match static_layout(prog, ty) {
                Some(sl) => {
                    let (slow, join) = g.slow_path(pc, &inst);
                    let words = g.layout_words(&sl, desc, slow);
                    let n = g.c64(words.len() as i64 * 8);
                    let (a, p) = g.temp_alloc(n, slow);
                    for (k, w) in words.into_iter().enumerate() {
                        g.b.ins().store(g.gf, w, p, k as i32 * 8);
                    }
                    g.st(dst, a);
                    g.join(join);
                }
                // A layout from a run-time descriptor on a native frame: the memo's words in
                // temporary memory, the step below where that declines. (Frame-mode code keeps its
                // step: the code cost more to compile than it saved.)
                None if g.nat.is_some()
                    && yavs_rt::count_rule_on()
                    && xstep_wide(f, &inst)
                    && let Some((dsz, n)) = layout_shape(prog, ty)
                    && dsz <= 4096 =>
                {
                    g.layout_into(pc, &inst, f, (ty, dst, desc), dsz, n)
                }
                // (A layout from a run-time descriptor on a native frame, as the other generator.)
                None if g.nat.is_some() && yavs_rt::count_rule_on() && xstep_wide(f, &inst) => {
                    g.native_step(pc, &inst, f)
                }
                None => g.step(pc, &inst),
            },
            Inst::Load { dst, addr, w } if let Some(var) = g.svar(addr, w) => {
                let v = g.b.use_var(var);
                g.st(dst, v);
            }
            Inst::Store { addr, src, w } if let Some(var) = g.svar(addr, w) => {
                let x = g.ld(src);
                let c = canon(&mut g.b, w, x);
                g.b.def_var(var, c);
            }
            Inst::Load { dst, addr, w } => {
                let (slow, join) = g.slow_path(pc, &inst);
                let a = g.ld(addr);
                let p = g.host(
                    a,
                    Some(addr),
                    Op::C(0),
                    Op::C(u64::from(w.bytes())),
                    false,
                    slow,
                );
                let nf = g.gf;
                match w {
                    Width::Sig => {
                        let lo = g.b.ins().load(I64, nf, p, 0);
                        let hi = g.b.ins().load(I64, nf, p, 8);
                        g.st(dst, lo);
                        g.st(Reg(dst.0 + 1), hi);
                    }
                    Width::B1 => {
                        let v = g.b.ins().uload8(I64, nf, p, 0);
                        g.st(dst, v);
                    }
                    Width::B4 => {
                        let v = g.b.ins().sload32(nf, p, 0);
                        g.st(dst, v);
                    }
                    Width::B8 => {
                        let v = g.b.ins().load(I64, nf, p, 0);
                        g.st(dst, v);
                    }
                }
                g.join(join);
            }
            Inst::Store { addr, src, w } => {
                let (slow, join) = g.slow_path(pc, &inst);
                let a = g.ld(addr);
                let p = g.host(
                    a,
                    Some(addr),
                    Op::C(0),
                    Op::C(u64::from(w.bytes())),
                    true,
                    slow,
                );
                let nf = g.gf;
                match w {
                    Width::Sig => {
                        let (lo, hi) = (g.ld(src), g.ld(Reg(src.0 + 1)));
                        g.b.ins().store(nf, lo, p, 0);
                        g.b.ins().store(nf, hi, p, 8);
                    }
                    Width::B1 => {
                        let v = g.ld(src);
                        g.b.ins().istore8(nf, v, p, 0);
                    }
                    Width::B4 => {
                        let v = g.ld(src);
                        g.b.ins().istore32(nf, v, p, 0);
                    }
                    Width::B8 => {
                        let v = g.ld(src);
                        g.b.ins().store(nf, v, p, 0);
                    }
                }
                g.join(join);
            }
            // A copy of a known size of up to 64 bytes in words: all loads before the stores, so
            // overlapping ranges copy as `memmove` does.
            Inst::Copy { dst, src, bytes }
                if g.kint(bytes)
                    .is_some_and(|n| n > 0 && n <= 64 && n % 8 == 0) =>
            {
                let n = g.kint(bytes).expect("guard") as u64;
                let (slow, join) = g.slow_path(pc, &inst);
                let (sa, da) = (g.ld(src), g.ld(dst));
                let ps = g.host(sa, Some(src), Op::C(0), Op::C(n), false, slow);
                let pd = g.host(da, Some(dst), Op::C(0), Op::C(n), true, slow);
                g.copy_words(pd, ps, n);
                g.join(join);
            }
            Inst::Copy { dst, src, bytes } => {
                let (slow, join) = g.slow_path(pc, &inst);
                let n = g.ld(bytes);
                let (sa, da) = (g.ld(src), g.ld(dst));
                let ps = g.host(sa, Some(src), Op::C(0), Op::V(n), false, slow);
                let pd = g.host(da, Some(dst), Op::C(0), Op::V(n), true, slow);
                g.b.ins().call(g.imp.mov, &[pd, ps, n]);
                g.join(join);
            }
            // A signal read that follows writes every byte: nothing to zero.
            Inst::Zero { addr, bytes } if g.read_covers(f.code.get(i + 1), addr, bytes) => {}
            // The zeroing of a temporary the optimiser keeps in a process frame (#668).
            Inst::Zero { addr, bytes } => {
                let (slow, join) = g.slow_path(pc, &inst);
                let n = u64::from(bytes);
                let a = g.ld(addr);
                let p = g.host(a, Some(addr), Op::C(0), Op::C(n), true, slow);
                g.zero_range(p, 0, n);
                g.join(join);
            }
            Inst::DopeLen { dst, dope, dim } => {
                let (slow, join) = g.slow_path(pc, &inst);
                let d = g.ld(dope);
                let n = g.dope_len(d, dope, u64::from(dim) * 24, slow);
                g.st(dst, n);
                g.join(join);
            }
            Inst::BoundsLen {
                dst,
                left,
                right,
                dir,
            } => {
                let (slow, join) = g.slow_path(pc, &inst);
                let (l, r, d) = (g.ld(left), g.ld(right), g.ld(dir));
                let (n, fits) = g.len_of(l, r, d);
                // Lengths above i64::MAX are the interpreter's error.
                let nn = g.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, n, 0);
                let okv = g.b.ins().band(fits, nn);
                g.guard(okv, slow);
                g.st(dst, n);
                g.join(join);
            }
            Inst::SubtypeCheck {
                dope, want, dims, ..
            } => {
                let (slow, join) = g.slow_path(pc, &inst);
                let (d, w) = (g.ld(dope), g.ld(want));
                for k in 0..u64::from(dims) {
                    let (a, oka) = g.dim_len(d, dope, k * 24, slow);
                    // A target of the constant pool (static bounds): its length is a constant.
                    let fixed = g.const_dim(want, k as u32).and_then(|(l, r, dir)| {
                        i64::try_from(yavs_ir::dim_len(l, r, dir == 1)?).ok()
                    });
                    if let Some(n) = fixed {
                        let eq = g.b.ins().icmp_imm_s(IntCC::Equal, a, n);
                        let okv = g.b.ins().band(oka, eq);
                        g.guard(okv, slow);
                        continue;
                    }
                    let (b, okb) = g.dim_len(w, want, k * 24, slow);
                    let eq = g.b.ins().icmp(IntCC::Equal, a, b);
                    let okv = g.b.ins().band(oka, okb);
                    let okv = g.b.ins().band(okv, eq);
                    g.guard(okv, slow);
                }
                g.join(join);
            }
            Inst::SlicePos {
                dst,
                dope,
                left,
                right,
                dir,
                ..
            } => {
                let (slow, join) = g.slow_path(pc, &inst);
                // A descriptor of the constant pool: its range is known now, as for `Pos`.
                let (l, r, d) = if let Some((l, r, d)) = g.const_dim(dope, 0) {
                    (g.c64(l), g.c64(r), g.c64(d))
                } else {
                    let a = g.ld(dope);
                    let p = g.host(a, Some(dope), Op::C(0), Op::C(24), false, slow);
                    g.dope_words(p)
                };
                let (x, y, w) = (g.ld(left), g.ld(right), g.ld(dir));
                let v = g.slice_in((l, r, d), (x, y, w), slow);
                g.st(dst, v);
                g.join(join);
            }
            Inst::RetBounds { left, right, dir } => {
                let at = g.mem_ld(MEM_RET_BOUNDS);
                for (k, r) in [left, right, dir].into_iter().enumerate() {
                    let v = g.ld(r);
                    g.b.ins()
                        .store(MemFlagsData::trusted(), v, at, (k * 8) as i32);
                }
            }
            Inst::TakeBounds { left, right, dir } => {
                let at = g.mem_ld(MEM_RET_BOUNDS);
                for (k, r) in [left, right, dir].into_iter().enumerate() {
                    let v =
                        g.b.ins()
                            .load(I64, MemFlagsData::trusted(), at, (k * 8) as i32);
                    g.st(r, v);
                }
            }
            Inst::BoundsSlice { dst, regs, .. } => {
                let Some(&[al, ar, ad, left, right, dir]) = f.regs(regs) else {
                    return Err("slice position without its operands".into());
                };
                let (slow, join) = g.slow_path(pc, &inst);
                let (l, r, d) = (g.ld(al), g.ld(ar), g.ld(ad));
                let (x, y, w) = (g.ld(left), g.ld(right), g.ld(dir));
                let v = g.slice_in((l, r, d), (x, y, w), slow);
                g.st(dst, v);
                g.join(join);
            }
            Inst::BoundsPos {
                dst,
                left,
                right,
                dir,
                idx,
                ..
            } => {
                let (slow, join) = g.slow_path(pc, &inst);
                let (l, r, d) = (g.ld(left), g.ld(right), g.ld(dir));
                let i = g.ld(idx);
                let v = g.pos_in((l, r, d), i, slow);
                g.st(dst, v);
                g.join(join);
            }
            // A run of 1 to 64 elements inside one plane block set to one code in place; a longer
            // run (or one across blocks) by `clift_lfill` on the blocks it covers; an empty run,
            // or a code or start out of range, is the interpreter's.
            Inst::LFill { base, idx, n, v } => {
                let (slow, join) = g.slow_path_x(pc, &inst, f);
                let code = g.ld(v);
                let okc =
                    g.b.ins()
                        .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, code, 8);
                g.guard(okc, slow);
                let cnt = g.ld(n);
                // (Loaded here, so both ways below use the same values.)
                let (av, iv) = (g.ld(base), g.ld(idx));
                let lo = g.b.ins().band_imm_s(iv, 63);
                let end = g.b.ins().iadd(lo, cnt);
                let one_blk =
                    g.b.ins()
                        .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, end, 64);
                let (wide, small, merge) =
                    (g.b.create_block(), g.b.create_block(), g.b.create_block());
                g.b.ins().brif(one_blk, small, &[], wide, &[]);
                // What either way loads or learns does not dominate the merge: both start, and the
                // merge goes on, from what holds here.
                let (cache, known, slots) = (g.cache.clone(), g.known.clone(), g.slots);
                g.b.switch_to_block(wide);
                let okn = g.b.ins().icmp_imm_s(IntCC::SignedGreaterThan, cnt, 0);
                g.guard(okn, slow);
                let oki = g.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, iv, 0);
                g.guard(oki, slow);
                let last = g.b.ins().iadd(iv, cnt);
                let words = g.b.ins().iadd_imm_s(last, 63);
                let words = g.b.ins().ushr_imm_s(words, 6);
                let bytes = g.b.ins().ishl_imm_s(words, 5);
                let p = g.host(av, Some(base), Op::C(0), Op::V(bytes), true, slow);
                g.b.ins().call(g.imp.lfill, &[p, iv, cnt, code]);
                g.b.ins().jump(merge, &[]);
                (g.cache, g.known, g.slots) = (cache.clone(), known.clone(), slots);
                g.b.switch_to_block(small);
                let n1 = g.b.ins().iadd_imm_s(cnt, -1);
                let okn = g.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, n1, 64);
                g.guard(okn, slow);
                let (p, sh) = g.logic_word(base, idx, true, slow);
                let end = g.b.ins().iadd(sh, cnt);
                let oke =
                    g.b.ins()
                        .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, end, 64);
                g.guard(oke, slow);
                let one = g.c64(1);
                let bit = g.b.ins().ishl(one, cnt);
                let low = g.b.ins().iadd_imm_s(bit, -1);
                let full = g.b.ins().icmp_imm_s(IntCC::Equal, cnt, 64);
                let ones = g.c64(-1);
                let low = g.b.ins().select(full, ones, low);
                let mask = g.b.ins().ishl(low, sh);
                let keep = g.b.ins().bnot(mask);
                for k in 0..4 {
                    let w = g.b.ins().load(I64, g.gf, p, k * 8);
                    let w = g.b.ins().band(w, keep);
                    let bit = g.b.ins().ushr_imm_s(code, i64::from(k));
                    let bit = g.b.ins().band_imm_s(bit, 1);
                    let neg = g.b.ins().ineg(bit);
                    let set = g.b.ins().band(mask, neg);
                    let w = g.b.ins().bor(w, set);
                    g.b.ins().store(g.gf, w, p, k * 8);
                }
                g.b.ins().jump(merge, &[]);
                (g.cache, g.known, g.slots) = (cache, known, slots);
                g.b.switch_to_block(merge);
                g.join(join);
            }
            // Equality of two logic arrays of `n` elements (1 or more): the four planes of the last
            // block of 64 under the mask of its elements, the blocks before it (more than 64
            // elements) by the host's byte compare; no elements is the interpreter's.
            Inst::LEq { dst, a, b, n } => {
                let (slow, join) = g.slow_path_x(pc, &inst, f);
                let cnt = g.ld(n);
                let okn =
                    g.b.ins()
                        .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, cnt, 0);
                g.guard(okn, slow);
                // Two null arrays are equal: no memory to find (a host step otherwise).
                let (body, done) = (g.b.create_block(), g.b.create_block());
                let res = g.b.append_block_param(done, I64);
                let none = g.b.ins().icmp_imm_s(IntCC::Equal, cnt, 0);
                let one = g.c64(1);
                g.b.ins()
                    .brif(none, done, &[BlockArg::Value(one)], body, &[]);
                g.b.switch_to_block(body);
                let words = g.b.ins().iadd_imm_s(cnt, 63);
                let words = g.b.ins().ushr_imm_s(words, 6);
                let bytes = g.b.ins().ishl_imm_s(words, 5);
                let av = g.ld(a);
                let pa = g.host(av, Some(a), Op::C(0), Op::V(bytes), false, slow);
                let bv = g.ld(b);
                let pb = g.host(bv, Some(b), Op::C(0), Op::V(bytes), false, slow);
                let last = g.b.ins().iadd_imm_s(bytes, -32);
                let (la, lb) = (g.b.ins().iadd(pa, last), g.b.ins().iadd(pb, last));
                let gf = g.gf;
                let mut diff = g.c64(0);
                for k in 0..4 {
                    let x = g.b.ins().load(I64, gf, la, k * 8);
                    let y = g.b.ins().load(I64, gf, lb, k * 8);
                    let d = g.b.ins().bxor(x, y);
                    diff = g.b.ins().bor(diff, d);
                }
                // The elements of the last block: 1 to 64.
                let rem = g.b.ins().iadd_imm_s(cnt, -1);
                let rem = g.b.ins().band_imm_s(rem, 63);
                let rem = g.b.ins().iadd_imm_s(rem, 1);
                let mask = g.low_mask(rem);
                let masked = g.b.ins().band(diff, mask);
                let tail = g.b.ins().icmp_imm_s(IntCC::Equal, masked, 0);
                let (wide, merge) = (g.b.create_block(), g.b.create_block());
                let front = g.b.append_block_param(merge, I64);
                let one = g.c64(1);
                let more = g.b.ins().icmp_imm_s(IntCC::SignedGreaterThan, cnt, 64);
                g.b.ins()
                    .brif(more, wide, &[], merge, &[BlockArg::Value(one)]);
                g.b.switch_to_block(wide);
                let c = g.b.ins().call(g.imp.memeq, &[pa, pb, last]);
                let r = g.b.inst_results(c)[0];
                g.b.ins().jump(merge, &[BlockArg::Value(r)]);
                g.b.switch_to_block(merge);
                let tail = g.b.ins().uextend(I64, tail);
                let v = g.b.ins().band(tail, front);
                g.b.ins().jump(done, &[BlockArg::Value(v)]);
                g.b.switch_to_block(done);
                g.st(dst, res);
                g.join(join);
            }
            // The elements as a number when all are '0' or '1' (plane 1 set, planes 2 and 3 clear).
            Inst::LKey { dst, a, n } => {
                let (slow, join) = g.slow_path_x(pc, &inst, f);
                let av = g.ld(a);
                let pa = g.host(av, Some(a), Op::C(0), Op::C(32), false, slow);
                let cnt = g.ld(n);
                let gf = g.gf;
                let p0 = g.b.ins().load(I64, gf, pa, 0);
                let p1 = g.b.ins().load(I64, gf, pa, 8);
                let p2 = g.b.ins().load(I64, gf, pa, 16);
                let p3 = g.b.ins().load(I64, gf, pa, 24);
                let not1 = g.b.ins().bnot(p1);
                let high = g.b.ins().bor(p2, p3);
                let other = g.b.ins().bor(not1, high);
                let mask = g.low_mask(cnt);
                let bad = g.b.ins().band(other, mask);
                let key = g.b.ins().band(p0, mask);
                let none = g.c64(-1);
                let v = g.b.ins().select(bad, none, key);
                g.st(dst, v);
                g.join(join);
            }
            // The bytes of two ranges compared.
            Inst::MemEq { dst, a, b, n } => {
                let (slow, join) = g.slow_path_x(pc, &inst, f);
                let k = g.ld(n);
                let av = g.ld(a);
                let pa = g.host(av, Some(a), Op::C(0), Op::V(k), false, slow);
                let bv = g.ld(b);
                let pb = g.host(bv, Some(b), Op::C(0), Op::V(k), false, slow);
                let c = g.b.ins().call(g.imp.memeq, &[pa, pb, k]);
                let v = g.b.inst_results(c)[0];
                g.st(dst, v);
                g.join(join);
            }
            // Physical times or divided by a real, as the interpreter computes it.
            Inst::Phys { op, dst, a, b } => {
                let k = match op {
                    yavs_ir::PhysOp::MulReal => yavs_interp::ARITH_PHYS_MUL,
                    yavs_ir::PhysOp::DivReal => yavs_interp::ARITH_PHYS_DIV,
                };
                let (x, y) = (g.ld(a), g.ld(b));
                let v = g.arith(k, x, y, pc);
                g.st(dst, v);
            }
            // The order of two arrays: one call of the interpreter's scan on the memory found.
            Inst::ArrCmp {
                dst,
                a,
                b,
                la,
                lb,
                w,
            } => {
                let (slow, join) = g.slow_path_x(pc, &inst, f);
                let size = |g: &mut Gen, n: Value| match w {
                    None => {
                        let k = g.b.ins().iadd_imm_s(n, 63);
                        let k = g.b.ins().ushr_imm_s(k, 6);
                        g.b.ins().ishl_imm_s(k, 5)
                    }
                    Some(w) => g.b.ins().imul_imm_s(n, i64::from(w.bytes())),
                };
                let (na, nb) = (g.ld(la), g.ld(lb));
                // A null operand has no memory to find: the order is the lengths' (LRM 9.2.3).
                let za = g.b.ins().icmp_imm_s(IntCC::NotEqual, na, 0);
                let zb = g.b.ins().icmp_imm_s(IntCC::NotEqual, nb, 0);
                let both = g.b.ins().band(za, zb);
                let (go, null) = (g.b.create_block(), g.b.create_block());
                g.branch(both, go, null);
                g.start(null);
                let lt = g.b.ins().icmp(IntCC::SignedLessThan, na, nb);
                let gt = g.b.ins().icmp(IntCC::SignedGreaterThan, na, nb);
                let (m1, one, zero) = (g.c64(-1), g.c64(1), g.c64(0));
                let v = g.b.ins().select(gt, one, zero);
                let v = g.b.ins().select(lt, m1, v);
                g.st(dst, v);
                g.join(join);
                g.start(go);
                let (sa, sb) = (size(&mut g, na), size(&mut g, nb));
                let av = g.ld(a);
                let pa = g.host(av, Some(a), Op::C(0), Op::V(sa), false, slow);
                let bv = g.ld(b);
                let pb = g.host(bv, Some(b), Op::C(0), Op::V(sb), false, slow);
                let wk = g.c64(w.map_or(0, |w| i64::from(w.bytes())));
                let c = g.b.ins().call(g.imp.arrcmp, &[pa, na, pb, nb, wk]);
                let v = g.b.inst_results(c)[0];
                g.st(dst, v);
                g.join(join);
            }
            Inst::LogicOp { op, dst, a, b, n } if logic_inline(op) => {
                g.logic_op(pc, &inst, f, op, dst, a, b, n)
            }
            Inst::NewFrame {
                dst,
                desc,
                dsize,
                data,
                size,
                fill,
            } if g.nat.is_some() => g.new_frame(pc, &inst, dst, desc, dsize, data, size, fill),
            Inst::Fill { dst, elem, n, size } if g.nat.is_some() => {
                g.fill_inst(pc, &inst, dst, elem, n, size)
            }
            Inst::Pos {
                dst,
                dope,
                dim,
                idx,
                ..
            } if let Some((l, r, dir)) = g.const_dim(dope, u32::from(dim)) => {
                // A descriptor of the constant pool: its dimension is known now (an empty one or
                // a bad direction word never gets here; the interpreter reports those).
                let (lo, hi) = if dir == 1 { (r, l) } else { (l, r) };
                let i = g.ld(idx);
                let rel = g.b.ins().iadd_imm_s(i, lo.wrapping_neg());
                let bad =
                    g.b.ins()
                        .icmp_imm_s(IntCC::UnsignedGreaterThan, rel, hi.wrapping_sub(lo));
                g.exit_if(bad, pc);
                let v = if dir == 1 {
                    let k = g.c64(l);
                    g.b.ins().isub(k, i)
                } else {
                    rel
                };
                g.st(dst, v);
                // Past the test the position is within the dimension: arithmetic on it (a
                // stride, a descending offset) needs no overflow test.
                g.iv_next = hi.checked_sub(lo).map(|w| (dst, (0, w)));
                note_site(7);
            }
            Inst::Pos {
                dst,
                dope,
                dim,
                idx,
                ..
            } => {
                let (slow, join) = g.slow_path(pc, &inst);
                let a = g.ld(dope);
                let p = g.host(
                    a,
                    Some(dope),
                    Op::C(u64::from(dim) * 24),
                    Op::C(24),
                    false,
                    slow,
                );
                let (l, r, dir) = g.dope_words(p);
                let i = g.ld(idx);
                let v = g.pos_in((l, r, dir), i, slow);
                g.st(dst, v);
                g.join(join);
            }
            Inst::Field {
                dst,
                base,
                layout,
                n,
            } => {
                let (slow, join) = g.slow_path(pc, &inst);
                let a = g.ld(layout);
                let p = g.host(
                    a,
                    Some(layout),
                    Op::C(16 + 8 * u64::from(n)),
                    Op::C(8),
                    false,
                    slow,
                );
                let off = g.b.ins().load(I64, g.gf, p, 0);
                let a = g.ld(base);
                let lo = g.lo32(a);
                let sum = g.b.ins().iadd(lo, off);
                // Both under 2^32 (the offset is checked as well): the sum does not wrap.
                let wide = g.b.ins().bor(off, sum);
                let big = g.b.ins().ushr_imm_s(wide, 32);
                let good = g.b.ins().icmp_imm_s(IntCC::Equal, big, 0);
                g.guard(good, slow);
                let v = g.b.ins().iadd(a, off);
                g.st(dst, v);
                g.join(join);
            }
            Inst::LGet { dst, base, idx } => {
                let (slow, join) = g.slow_path(pc, &inst);
                let (p, sh) = g.logic_word(base, idx, false, slow);
                let mut code = g.c64(0);
                for k in 0..4 {
                    let w = g.b.ins().load(I64, g.gf, p, k * 8);
                    let bit = g.b.ins().ushr(w, sh);
                    let bit = g.b.ins().band_imm_s(bit, 1);
                    let bit = g.b.ins().ishl_imm_s(bit, i64::from(k));
                    code = g.b.ins().bor(code, bit);
                }
                g.st(dst, code);
                g.join(join);
                // Four bits, here and from the step.
                g.iv_next = Some((dst, (0, 15)));
            }
            Inst::LSet { base, idx, v } => {
                let (slow, join) = g.slow_path(pc, &inst);
                let code = g.ld(v);
                // A code beyond 'U' to '-' is the interpreter's error.
                if !g.codes.contains(&v) {
                    let okc =
                        g.b.ins()
                            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, code, 8);
                    g.guard(okc, slow);
                }
                let (p, sh) = g.logic_word(base, idx, true, slow);
                let one = g.c64(1);
                let one = g.b.ins().ishl(one, sh);
                let keep = g.b.ins().bnot(one);
                for k in 0..4 {
                    let w = g.b.ins().load(I64, g.gf, p, k * 8);
                    let w = g.b.ins().band(w, keep);
                    let bit = g.b.ins().ushr_imm_s(code, i64::from(k));
                    let bit = g.b.ins().band_imm_s(bit, 1);
                    let bit = g.b.ins().ishl(bit, sh);
                    let w = g.b.ins().bor(w, bit);
                    g.b.ins().store(g.gf, w, p, k * 8);
                }
                g.join(join);
            }
            Inst::SigVal {
                dst,
                sig,
                offset,
                len,
            } => {
                // A constant reference: the entry tested the table.
                let max = i64::from(u32::MAX);
                if g.sig_ok
                    && let (Some(o), Some(l)) = (g.kint(offset), g.kint(len))
                    && (0..=max).contains(&o)
                    && (0..=max).contains(&l)
                {
                    let v = g.c64(i64::from(sig) << 32 | o);
                    g.st(dst, v);
                    let lv = g.c64(l);
                    g.st(Reg(dst.0 + 1), lv);
                    g.sigval_next = Some(SigConst {
                        dst,
                        sig,
                        off: o,
                        len: l,
                        run: false,
                    });
                    continue;
                }
                // A copy: the signal's form is a fact whatever the element, which is one compare
                // (a failed index check came before; if not, the interpreter goes on from here).
                if let (Some(fs), Some(l)) = (g.facts, g.kint(len))
                    && let Some(fa) = fs.sig(sig)
                    && (1..=i64::from(fa.len)).contains(&l)
                {
                    let o = g.ld(offset);
                    let bad =
                        g.b.ins()
                            .icmp_imm_s(IntCC::UnsignedGreaterThan, o, i64::from(fa.len) - l);
                    // Not `exit_if`: no error of its own, the interpreter's `SigVal` passes.
                    let (out, cont) = (g.b.create_block(), g.b.create_block());
                    g.b.set_cold_block(out);
                    g.brif_split(bad, out, cont);
                    g.b.switch_to_block(out);
                    g.leave_at(pc);
                    g.b.switch_to_block(cont);
                    let v = g.b.ins().bor_imm_s(o, i64::from(sig) << 32);
                    g.st(dst, v);
                    let lv = g.c64(l);
                    g.st(Reg(dst.0 + 1), lv);
                    g.sdyn_new = Some(SigConst {
                        dst,
                        sig,
                        off: 0,
                        len: l,
                        run: true,
                    });
                    continue;
                }
                // `Machine::sig_val`: element range within u32, an instance signal.
                let (slow, join) = g.slow_path(pc, &inst);
                let (o, l) = (g.ld(offset), g.ld(len));
                // Both within u32: one test of their bits above it (a length of the code there
                // already).
                let ol = match g.const_of(l) {
                    Some(k) if (0..=max).contains(&k) => o,
                    _ => g.b.ins().bor(o, l),
                };
                let okv =
                    g.b.ins()
                        .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, ol, max);
                let n = g.mem_ld(MEM_NSIGS);
                let s = g.c64(i64::from(sig));
                let has = g.b.ins().icmp(IntCC::UnsignedLessThan, s, n);
                let okv = g.b.ins().band(okv, has);
                g.guard(okv, slow);
                let v = g.b.ins().bor_imm_s(o, i64::from(sig) << 32);
                g.st(dst, v);
                g.st(Reg(dst.0 + 1), l);
                g.join(join);
            }
            // A part of a reference of one range (a signal parameter's element or slice); a
            // reference of several parts or a range out of bounds is the interpreter's.
            Inst::SigSlice {
                dst,
                sig,
                offset,
                len,
            } => {
                let (slow, join) = g.slow_path_x(pc, &inst, f);
                let (lo, hi) = (g.ld(sig), g.ld(Reg(sig.0 + 1)));
                let (o, l) = (g.ld(offset), g.ld(len));
                let max = i64::from(u32::MAX);
                let base = g.b.ins().ushr_imm_s(lo, 32);
                let one = g.b.ins().icmp_imm_s(IntCC::NotEqual, base, max);
                let a = g.b.ins().icmp_imm_s(IntCC::UnsignedLessThanOrEqual, o, max);
                let b = g.b.ins().icmp_imm_s(IntCC::UnsignedLessThanOrEqual, l, max);
                let ok = g.b.ins().band(one, a);
                let ok = g.b.ins().band(ok, b);
                g.guard(ok, slow);
                let end = g.b.ins().iadd(o, l);
                let inside = g.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, end, hi);
                let at = g.lo32(lo);
                let at = g.b.ins().iadd(at, o);
                let fits =
                    g.b.ins()
                        .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, at, max);
                let ok = g.b.ins().band(inside, fits);
                g.guard(ok, slow);
                let v = g.b.ins().iadd(lo, o);
                g.st(dst, v);
                g.st(Reg(dst.0 + 1), l);
                g.join(join);
                g.slice_new = g
                    .kint(len)
                    .filter(|l| (1..=64).contains(l))
                    .map(|l| (dst, l));
            }
            Inst::MakeDope { at, parts } => {
                let rs = f.regs(parts).ok_or("operand list out of range")?;
                let (slow, join) = g.slow_path(pc, &inst);
                let a = g.ld(at);
                let p = g.host(
                    a,
                    Some(at),
                    Op::C(0),
                    Op::C(rs.len() as u64 * 8),
                    true,
                    slow,
                );
                for (k, &r) in rs.iter().enumerate() {
                    let v = g.ld(r);
                    g.b.ins().store(g.gf, v, p, k as i32 * 8);
                }
                g.join(join);
            }
            // Length and offsets known: nothing about the shape is left to run time. The tests of
            // the access stay (`host`), it folds only those the constants prove.
            Inst::LCopy {
                dst,
                dst_off,
                src,
                src_off,
                n,
            } if lcopy_shape(g.kint(n), g.kint(src_off), g.kint(dst_off)).is_some() => {
                let (k, so, d) =
                    lcopy_shape(g.kint(n), g.kint(src_off), g.kint(dst_off)).expect("guard");
                // Nothing to copy: no memory is touched, as in the interpreter.
                if k != 0 {
                    let (slow, join) = g.slow_path(pc, &inst);
                    let (s0, d0) = (so % 64, d % 64);
                    let (ns, nd) = ((s0 + k).div_ceil(64), (d0 + k).div_ceil(64));
                    let (sa, da) = (g.ld(src), g.ld(dst));
                    let (sb, db) = (so / 64 * 32, d / 64 * 32);
                    // A result's words (`fwd`) stand for its planes.
                    let ps = match g.fwd {
                        Some(_) => g.c64(0),
                        None => g.host(sa, Some(src), Op::C(sb), Op::C(ns * 32), false, slow),
                    };
                    let pd = g.host(da, Some(dst), Op::C(db), Op::C(nd * 32), true, slow);
                    if g.fwd.is_some() && result_leave() {
                        let no = g.b.ins().iconst(I8, 0);
                        g.guard(no, slow);
                    }
                    if k <= 64 {
                        g.lcopy_const(pd, d0, ps, s0, k);
                    } else {
                        let [vnd, vd0, vns, vs0, vk] = [nd, d0, ns, s0, k].map(|v| g.c64(v as i64));
                        g.b.ins()
                            .call(g.imp.lcopy, &[pd, vnd, vd0, ps, vns, vs0, vk]);
                    }
                    g.join(join);
                }
            }
            Inst::LCopy {
                dst,
                dst_off,
                src,
                src_off,
                n,
            } => {
                let (slow, join) = g.slow_path(pc, &inst);
                let (k, so, d) = (g.ld(n), g.ld(src_off), g.ld(dst_off));
                // Nothing to copy: no memory is touched, as in the interpreter.
                let go = g.b.create_block();
                let z = g.b.ins().icmp_imm_s(IntCC::Equal, k, 0);
                g.brif_split(z, join, go);
                g.b.switch_to_block(go);
                let small =
                    |g: &mut Gen, v| g.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, v, 1 << 32);
                let (sk, ss, sd) = (small(&mut g, k), small(&mut g, so), small(&mut g, d));
                let okv = g.b.ins().band(sk, ss);
                let okv = g.b.ins().band(okv, sd);
                g.guard(okv, slow);
                // First block, block count, first element in it.
                let blocks = |g: &mut Gen, off| {
                    let b0 = g.b.ins().ushr_imm_s(off, 6);
                    let last = g.b.ins().iadd(off, k);
                    let last = g.b.ins().iadd_imm_s(last, -1);
                    let b1 = g.b.ins().ushr_imm_s(last, 6);
                    let nb = g.b.ins().isub(b1, b0);
                    let nb = g.b.ins().iadd_imm_s(nb, 1);
                    let first = g.b.ins().ishl_imm_s(b0, 6);
                    (b0, nb, g.b.ins().isub(off, first))
                };
                let (sb0, ns, s0) = blocks(&mut g, so);
                let (db0, nd, d0) = blocks(&mut g, d);
                let (sb, sn) = (g.b.ins().ishl_imm_s(sb0, 5), g.b.ins().ishl_imm_s(ns, 5));
                let (db, dn) = (g.b.ins().ishl_imm_s(db0, 5), g.b.ins().ishl_imm_s(nd, 5));
                let (sa, da) = (g.ld(src), g.ld(dst));
                let ps = match g.fwd {
                    Some(_) => g.c64(0),
                    None => g.host(sa, Some(src), Op::V(sb), Op::V(sn), false, slow),
                };
                let pd = g.host(da, Some(dst), Op::V(db), Op::V(dn), true, slow);
                // Up to 64 elements: at most two blocks each side, shifted in registers, when the
                // count is a constant (an element of an array of logic arrays) or, in a native
                // frame, known at run time only and copied to the start of the destination (a
                // slice of bounds from a parameter or a generic returned: one block to write);
                // more calls.
                let runtime = g.kint(n).is_none() && g.kint(dst_off) == Some(0) && g.nat.is_some();
                if g.fwd.is_some() {
                    // A result's words: up to 64 elements from their start (`in_place_results`).
                    if result_leave() {
                        let no = g.b.ins().iconst(I8, 0);
                        g.guard(no, slow);
                    }
                    g.lcopy_inline(pd, Some((nd, d0)), ps, ns, s0, k);
                    g.join(join);
                } else {
                    if runtime || g.kint(n).is_some_and(|v| v <= 64) {
                        if runtime {
                            note_site(6);
                        }
                        let few = g.b.ins().icmp_imm_s(IntCC::UnsignedLessThanOrEqual, k, 64);
                        let (inl, call) = (g.b.create_block(), g.b.create_block());
                        g.brif_split(few, inl, call);
                        g.b.switch_to_block(inl);
                        let to = (!runtime).then_some((nd, d0));
                        g.lcopy_inline(pd, to, ps, ns, s0, k);
                        g.b.ins().jump(join, &[]);
                        g.b.switch_to_block(call);
                    }
                    g.b.ins().call(g.imp.lcopy, &[pd, nd, d0, ps, ns, s0, k]);
                    g.join(join);
                }
            }
            Inst::Call { func, args, dst } => {
                let nr = g.imp.natives.get(&func).copied();
                let callee = prog.func(func);
                match (nr, callee) {
                    (Some(nr), Some(callee))
                        if call_fits(f, prog.base_of(id), callee, args, false) =>
                    {
                        // A cheap body runs faster than the probe (`MemoSig::dear`).
                        let memo = prog
                            .memo_sig(func)
                            .filter(|m| m.cells as usize == f.regs(args).map_or(0, <[_]>::len));
                        if memo.is_some_and(|m| !m.dear) {
                            note_site(8);
                        }
                        let memo = memo.filter(|m| m.dear).map(MemoShape::of);
                        let caller = prog.base_of(id);
                        g.native_call(
                            pc, &inst, caller, f, nr, func, callee, args, dst, None, memo,
                        )
                    }
                    _ => g.step(pc, &inst),
                }
            }
            Inst::CallProt {
                func,
                obj,
                args,
                dst,
            } => {
                let nr = g.imp.natives.get(&func).copied();
                let callee = prog.func(func);
                match (nr, callee) {
                    (Some(nr), Some(callee))
                        if call_fits(f, prog.base_of(id), callee, args, true)
                            && obj.0 < f.reg_ty.len() as u32 =>
                    {
                        g.native_call(
                            pc,
                            &inst,
                            prog.base_of(id),
                            f,
                            nr,
                            func,
                            callee,
                            args,
                            dst,
                            Some(obj),
                            None,
                        )
                    }
                    _ => g.step(pc, &inst),
                }
            }
            Inst::CondBr { c: r, t, f: e } => {
                let x = g.ld(r);
                let (tb, eb) = (block_bb(t)?, block_bb(e)?);
                g.brif_split(x, tb, eb);
                open = false;
            }
            Inst::Br { to } => {
                let tb = block_bb(to)?;
                // A process that never suspends polls the stop request (#737) and counts its
                // jumps back (#583) at every retreating `Br`; at a request and at every
                // `SPIN_CHECK`th jump it leaves at this `Br`, whose interpreter step suspends,
                // trims or reports it, as under the LLVM tier.
                if backs.contains(&pc) && f.blocks.get(to).is_some_and(|b| b.start <= pc) {
                    g.spin_poll(pc);
                }
                g.b.ins().jump(tb, &[]);
                open = false;
            }
            Inst::Case { v, table } => {
                let t = prog
                    .cases
                    .get(table)
                    .ok_or_else(|| format!("no case table {}", table.0))?;
                let x = g.ld(v);
                // ponytail: a compare chain per arm; a Switch for dense tables if case-heavy
                // code ever shows in profiles.
                for &(lo, hi, to) in &t.arms {
                    let hit = if lo == hi {
                        g.b.ins().icmp_imm_s(IntCC::Equal, x, lo)
                    } else {
                        let ge = g.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, x, lo);
                        let le = g.b.ins().icmp_imm_s(IntCC::SignedLessThanOrEqual, x, hi);
                        g.b.ins().band(ge, le)
                    };
                    let next = g.b.create_block();
                    let tb = block_bb(to)?;
                    g.brif_split(hit, tb, next);
                    g.b.switch_to_block(next);
                }
                let d = block_bb(t.default)?;
                g.b.ins().jump(d, &[]);
                open = false;
            }
            Inst::SigReadScalar { dst, .. } if let Some(sv) = fixed => {
                g.sig_read_fixed(pc, dst, sv)
            }
            Inst::SigReadScalar { dst, sig } => g.sig_read_scalar(pc, dst, sig),
            Inst::Edge { dst, kind, sig } => g.edge(pc, kind, sig, dst, 0),
            Inst::SigAttr {
                dst,
                kind: yavs_ir::AttrKind::Event,
                sig,
            } if g.nat.is_none() => g.sig_event(pc, dst, sig),
            Inst::Drive {
                driver,
                target: Some(t),
                wave,
                n,
                mode,
                reject: None,
            } => g.drive_block(pc, Ok(driver), t, wave, n, mode),
            Inst::DriveSlot {
                slot,
                target,
                wave,
                n,
                mode,
                reject: None,
            } => g.drive_block(pc, Err(slot), target, wave, n, mode),
            Inst::WaitOn { sig }
                if g.nat.is_none() && matches!(f.code.get(i + 1), Some(Inst::Suspend { .. })) =>
            {
                g.wait_suspend(pc, sig)
            }
            Inst::WaitOn { sig } if g.nat.is_none() => g.wait_on(pc, sig),
            Inst::WaitAt { t }
                if g.nat.is_none() && matches!(f.code.get(i + 1), Some(Inst::Suspend { .. })) =>
            {
                g.wait_at(pc, t, false)
            }
            Inst::WaitFor { t }
                if g.nat.is_none() && matches!(f.code.get(i + 1), Some(Inst::Suspend { .. })) =>
            {
                g.wait_at(pc, t, true)
            }
            Inst::TimedOut { dst } if g.nat.is_none() => g.timed_out(pc, &inst, dst),
            Inst::WaitEdge { sig, kind } if g.nat.is_none() => g.wait_edge(pc, sig, kind.code()),
            Inst::SigRead { dst, sig } => g.sig_read(pc, dst, sig),
            // Through the signal callback rather than a step (#790), as the LLVM tier does; a
            // native frame keeps its own way.
            Inst::SigScatter {
                src,
                desc,
                tab,
                driver,
                ops,
                mode,
                has: 0,
            } if g.nat.is_none() => {
                let after = f.regs(ops).and_then(|o| o.first().copied());
                g.scatter(pc, prog, driver, src, desc, tab, after, mode);
            }
            Inst::SigScatter {
                src,
                desc,
                tab,
                driver,
                ops,
                mode,
                has: yavs_ir::SCATTER_PART,
            } if g.nat.is_none() => {
                if let Some(&[after, first, outer]) = f.regs(ops) {
                    g.scatter_part(
                        pc,
                        prog,
                        driver,
                        src,
                        desc,
                        tab,
                        [after, first, outer],
                        mode,
                    );
                } else {
                    g.signal(pc, 0);
                }
            }
            Inst::SigGather {
                dst,
                desc,
                tab,
                part: None,
            } if g.nat.is_none() => g.gather(pc, prog, dst, desc, tab),
            Inst::SigGather { .. } | Inst::SigScatter { .. } if g.nat.is_none() => g.signal(pc, 0),
            Inst::WaitOn { .. }
            | Inst::WaitFor { .. }
            | Inst::DriveSlot { .. }
            | Inst::Drive { .. }
            | Inst::Suspend { .. } => g.signal(pc, 0),
            Inst::CallNative { native, args, dst } => {
                // Read in place only on the in-place `ieee` way; every other way gets the
                // temporaries first.
                if let Some(ops) = inplace.get(&pc) {
                    if ieee_way(prog, f, &inst, native, args, dst) {
                        g.inplace = ops.clone();
                    } else {
                        g.make_temps(f, ops);
                    }
                }
                match native_kind(prog, f, native, args, dst) {
                    Some(NativeKind::Table(t, rs, d)) => {
                        let (slow, join) = g.slow_path(pc, &inst);
                        let mut idx = g.c64(0);
                        for r in rs {
                            // A code beyond the nine is the native's error (a table's result in
                            // this block is one of them).
                            let x = g.ld(r);
                            if !g.codes.contains(&r) {
                                let okc =
                                    g.b.ins().icmp_imm_s(IntCC::UnsignedLessThanOrEqual, x, 8);
                                g.guard(okc, slow);
                            }
                            let i9 = g.b.ins().imul_imm_s(idx, 9);
                            idx = g.b.ins().iadd(i9, x);
                        }
                        let gv = *ok(g.imp.tables.get(&t), "table native without data")?;
                        let base = g.b.ins().symbol_value(I64, gv);
                        let p = g.b.ins().iadd(base, idx);
                        let v = g.b.ins().uload8(I64, g.gf, p, 0);
                        g.st(d, v);
                        g.join(join);
                        g.code_new = Some(d);
                        g.iv_next = Some((d, (0, 8)));
                    }
                    Some(NativeKind::Edge(rising)) => {
                        let e = if rising { 1 } else { 2 };
                        match (f.regs(args), dst) {
                            (Some(&[s]), Some(d)) => {
                                let kind = if rising {
                                    yavs_ir::EdgeKind::Rising
                                } else {
                                    yavs_ir::EdgeKind::Falling
                                };
                                g.edge(pc, kind, s, d, e)
                            }
                            _ => g.signal(pc, e),
                        }
                    }
                    None if let Some(v) = uniform_regs(prog, f, native, args, dst) => {
                        g.uniform_fast(pc, &inst, f, native, args, v)?
                    }
                    None if frame_direct(prog, f, &inst)
                        && yavs_interp::light_native(prog, f, native, args)
                        && let Some(op) = ieee_fast(prog, f, native, args, dst) =>
                    {
                        g.ieee_native(pc, &inst, f, op, native, args, dst)?
                    }
                    None if frame_direct(prog, f, &inst) => {
                        g.native_direct(pc, &inst, f, native, args, dst)?
                    }
                    // Cold natives leave a native frame for the interpreter: what they do.
                    None if g.nat.is_some()
                        && prog
                            .natives
                            .get(native)
                            .is_some_and(|n| yavs_interp::cold_native(&n.symbol)) =>
                    {
                        g.deopt_here(pc)
                    }
                    None => g.step(pc, &inst),
                }
            }
            Inst::Free { ptr } => g.free(pc, &inst, ptr),
            Inst::New {
                dst,
                ty,
                init,
                size,
                shared,
            } if g.nat.is_none() || xstep_wide(f, &inst) => {
                g.new_obj(pc, &inst, f, dst, ty, None, init, size, 0, shared)
            }
            Inst::NewFill {
                dst,
                ty,
                desc,
                dsize,
                data,
                size,
                fill,
                shared,
            } if g.nat.is_none() || xstep_wide(f, &inst) => g.new_obj(
                pc,
                &inst,
                f,
                dst,
                ty,
                Some((desc, dsize)),
                data,
                size,
                fill,
                shared,
            ),
            _ if g.nat.is_some() && xstep_wide(f, &inst) => g.native_step(pc, &inst, f),
            _ => g.step(pc, &inst),
        }
    }
    if let Some(why) = g.bad.take() {
        return Err(format!("no native frame: {why}"));
    }
    if open {
        // Falling off the end: the interpreter reports it.
        g.leave_at(n as u32);
    }
    // The slow paths, after the body (a slow path may add more).
    g.settle();
    g.drop_pend();
    g.defer = false;
    // The code from here on has no pc of the body: what holds everywhere is all that is known
    // (#1089). A slow path's `native_step` reads its operands through `ld`.
    g.known.clone_from(&base_known);
    if let Some(d) = dispatch {
        g.b.switch_to_block(d);
        let other = g.b.create_block();
        let mut sw = Switch::new();
        let mut stubs = Vec::new();
        for (i, bb) in bbs.iter().enumerate() {
            if let Some(bb) = *bb
                && !once[i]
            {
                let to = if lparams[i].is_empty() {
                    bb
                } else {
                    let s = g.b.create_block();
                    stubs.push((s, bb, std::mem::take(&mut lparams[i])));
                    s
                };
                sw.set_entry(i as u128, to);
            }
        }
        sw.emit(&mut g.b, pc_in, other);
        g.b.switch_to_block(other);
        g.b.ins().jump(g.exit, &[BlockArg::Value(pc_in)]);
        for (s, bb, rs) in stubs {
            g.b.switch_to_block(s);
            let args: Vec<BlockArg> = rs
                .iter()
                .map(|&r| BlockArg::Value(g.b.ins().load(I64, g.rf, g.regs, r as i32 * 8)))
                .collect();
            g.b.ins().jump(bb, &args);
        }
    }
    // Frame mode, processes: a slow path no branch leads to (an access proved inside the frame)
    // is not made. Slow paths may lead to others: what they reach is made after them.
    let park = g.nat.is_none() && f.kind == FuncKind::Process;
    let (mut reached, mut seen) = (Vec::new(), 0);
    let mut parked: Vec<Slow> = Vec::new();
    let mut next_slow = 0;
    loop {
        if park {
            branched_to(g.b.func, &mut reached, &mut seen);
        }
        if next_slow == g.slows.len() {
            if parked.is_empty() {
                break;
            }
            let (now, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut parked)
                .into_iter()
                .partition(|s| reached[s.block.as_u32() as usize]);
            parked = rest;
            if now.is_empty() {
                break;
            }
            g.slows.extend(now);
        }
        let s = g.slows[next_slow];
        next_slow += 1;
        if park && !reached[s.block.as_u32() as usize] {
            parked.push(s);
            continue;
        }
        g.b.set_cold_block(s.block);
        g.b.switch_to_block(s.block);
        if srcmap() {
            g.b.set_srcloc(ir::SourceLoc::new(s.pc + 1));
        }
        g.clear();
        // The registers deferred before the instruction, for the step.
        if let Some(rs) = g.snaps.remove(&s.block) {
            g.store_regs(&rs);
        }
        // The definitions the join takes, from the frame the step wrote.
        let back = |g: &mut Gen| -> Vec<BlockArg> {
            g.jparams.get(&s.join).map_or_else(Vec::new, |rs| {
                rs.clone()
                    .into_iter()
                    .map(|r| BlockArg::Value(g.b.ins().load(I64, g.rf, g.regs, r as i32 * 8)))
                    .collect()
            })
        };
        if let Some(r) = s.read {
            let ent = g.b.ins().iadd_imm_s(r.tab, r.at);
            let off = g.c64(r.off);
            let first = g.b.func.dfg.num_blocks();
            let v = g.sig_read_other(ent, off, r.step);
            for k in first..g.b.func.dfg.num_blocks() {
                g.b.set_cold_block(Block::from_u32(k as u32));
            }
            g.b.ins().store(g.rf, v, g.regs, r.dst.0 as i32 * 8);
            g.b.ins().jump(s.join, &[BlockArg::Value(v)]);
            continue;
        }
        if s.xstep && g.nat.is_some() {
            let inst = f.code[s.pc as usize];
            g.native_step(s.pc, &inst, f);
            g.hold_recheck();
            g.b.ins().jump(s.join, &[]);
            continue;
        }
        if s.endstmt && g.nat.is_some() {
            let base = g.nat_temp_base();
            g.b.ins().call(g.imp.endstmt, &[g.env, g.mem, base]);
            g.hold_recheck();
            g.b.ins().jump(s.join, &[]);
            continue;
        }
        if s.endstmt {
            let base = g.mem_ld(MEM_TEMP_BASE);
            g.b.ins().call(g.imp.endstmt, &[g.env, g.mem, base]);
            let args = back(&mut g);
            g.b.ins().jump(s.join, &args);
            continue;
        }
        if g.nat.is_some() {
            // The interpreter executes the instruction in the materialised frame.
            g.leave_at(s.pc);
            continue;
        }
        // The stepped instruction, or the interpreter after it, may read a result's temporary.
        g.fill_result(s.pc);
        if let Some(e) = s.edge {
            let (p, ev) = (g.c32(s.pc), g.c32(e));
            g.call_go(g.imp.signal, &[p, ev], false);
            let args = back(&mut g);
            g.b.ins().jump(s.join, &args);
            continue;
        }
        let at = if s.keep { s.pc | KEEP } else { s.pc };
        let pcv = g.c32(at);
        g.call_go(g.imp.step, &[pcv], false);
        let args = back(&mut g);
        g.b.ins().jump(s.join, &args);
    }
    if let Some(why) = g.broken.take() {
        return Err(format!("deferred stores: {why} (a bug in yavs)"));
    }
    // The exit block.
    g.b.set_srcloc(ir::SourceLoc::default());
    g.b.switch_to_block(g.exit);
    if cfg!(debug_assertions) && BREAK.load(std::sync::atomic::Ordering::Relaxed) {
        // Test aid (`tests/verifier.rs`): a type error only the verifier sees.
        let (a, b) = (g.c64(1), g.c32(1));
        g.b.ins().iadd(a, b);
    }
    if g.nat.is_some() {
        // (`yavs_rt_deopt` set `Mem::ndeopt`: the caller sees the frames recorded.)
        g.record_frame(f, exit_pc);
        let zero = g.c64(0);
        g.b.ins().return_(&[zero]);
    } else {
        if let Some(v) = g.spin {
            let n = g.b.use_var(v);
            let at = g.mem_ld(MEM_SPIN);
            g.b.ins().store(MemFlagsData::trusted(), n, at, 0);
        }
        let out = match g.batch {
            // The kept drives go before the return; a refused one returns its pc.
            Some(bt) => {
                let n = g.b.use_var(bt.count);
                let (fl, done) = (g.b.create_block(), g.b.create_block());
                let out = g.b.append_block_param(done, I32);
                g.b.set_cold_block(fl);
                g.b.ins()
                    .brif(n, fl, &[], done, &[BlockArg::Value(exit_pc)]);
                g.b.switch_to_block(fl);
                let r = g.flush_call(n);
                let bad =
                    g.b.ins()
                        .icmp_imm_s(IntCC::NotEqual, r, i64::from(GO as i32));
                let w = g.b.ins().select(bad, r, exit_pc);
                g.b.ins().jump(done, &[BlockArg::Value(w)]);
                g.b.switch_to_block(done);
                out
            }
            None => exit_pc,
        };
        g.b.ins().return_(&[out]);
    }
    g.b.seal_all_blocks();
    g.b.finalize(cfg);
    Ok(g.stepped)
}

impl Gen<'_> {
    fn clear(&mut self) {
        // A deferred register of an earlier instruction keeps its value: it dominates every block
        // of the instructions after it up to the next block start, which stores it.
        self.cache.fill(None);
        for &r in &self.plist {
            self.cache[r as usize] = self.pend[r as usize];
        }
        self.slots = None;
        if !self.fresh.is_empty() {
            debug_assert!(
                false,
                "deferred definitions lost at a block start, pc {}",
                self.pc
            );
            self.broken
                .get_or_insert_with(|| format!("deferred definitions lost at pc {}", self.pc));
        }
    }

    /// Whether register `r` is live before `pc` (every register when liveness is not known).
    fn live_at(&self, pc: u32, r: usize) -> bool {
        self.live.as_ref().is_none_or(|l| {
            l.row(pc as usize)
                .get(r / 64)
                .is_some_and(|w| w >> (r % 64) & 1 != 0)
        })
    }

    /// The deferred registers of earlier instructions live before `pc`.
    fn pend_live(&self, pc: u32) -> Vec<(u32, Value)> {
        let mut rs: Vec<(u32, Value)> = self
            .plist
            .iter()
            .filter_map(|&r| Some((r, self.pend[r as usize]?)))
            .filter(|&(r, _)| self.live_at(pc, r as usize))
            .collect();
        rs.sort_unstable_by_key(|x| x.0);
        rs.dedup_by_key(|x| x.0);
        rs
    }

    fn store_regs(&mut self, rs: &[(u32, Value)]) {
        for &(r, v) in rs {
            self.b.ins().store(self.rf, v, self.regs, r as i32 * 8);
        }
    }

    /// The definitions of the instruction just generated become deferred registers.
    fn settle(&mut self) {
        for r in std::mem::take(&mut self.fresh) {
            self.pend[r as usize] = self.cache[r as usize];
            self.plist.push(r);
        }
    }

    /// Store everything deferred that is live at `pc` (and the definitions of the instruction being
    /// generated): the frame holds every register from here on.
    fn spill(&mut self, pc: u32) {
        let mut rs = self.pend_live(pc);
        for r in std::mem::take(&mut self.fresh) {
            if let Some(v) = self.cache[r as usize] {
                rs.retain(|x| x.0 != r);
                rs.push((r, v));
            }
        }
        self.store_regs(&rs);
        self.drop_pend();
    }

    /// Forget the deferred registers (the frame holds them, or they are dead).
    fn drop_pend(&mut self) {
        for r in std::mem::take(&mut self.plist) {
            self.pend[r as usize] = None;
        }
    }

    /// The variable of the closed frame's slot a load or store of `w` through `addr` reaches.
    fn svar(&self, addr: Reg, w: Width) -> Option<Variable> {
        let o = self.frame_of(addr)?;
        let n = self.nat.as_ref()?;
        n.svars
            .iter()
            .find(|s| u64::from(s.0) == o && s.1 == w)
            .map(|s| s.2)
    }

    /// The frame slot offset `r` holds the address of, if known.
    fn frame_of(&self, r: Reg) -> Option<u64> {
        if let Some(Some((AddrSpace::Frame, off))) = self.pre.get(r.0 as usize) {
            return Some(u64::from(*off));
        }
        match self.known.get(r.0 as usize) {
            Some(Some(Known::Frame(o))) => Some(*o),
            _ => None,
        }
    }

    fn op(&mut self, o: Op) -> Value {
        match o {
            Op::C(v) => self.c64(v as i64),
            Op::V(v) => v,
        }
    }

    /// The pointer to the frame's slots.
    fn slots(&mut self) -> Value {
        if let Some(n) = &self.nat {
            return n.slots;
        }
        if let Some(v) = self.slots {
            return v;
        }
        let v = self.mem_ld(MEM_SLOTS);
        self.slots = Some(v);
        v
    }

    fn c64(&mut self, v: i64) -> Value {
        self.b.ins().iconst(I64, v)
    }

    /// The value of `v` when it is an integer constant.
    fn const_of(&self, v: Value) -> Option<i64> {
        let dfg = &self.b.func.dfg;
        match dfg.value_def(v) {
            ir::ValueDef::Result(inst, 0) => match dfg.insts[inst] {
                ir::InstructionData::UnaryImm {
                    opcode: ir::Opcode::Iconst,
                    imm,
                } => Some(imm.bits()),
                _ => None,
            },
            _ => None,
        }
    }

    /// The offset in its 4 GiB window of the address in `base` when it is a constant the
    /// generator knows (a frame, constant or instance offset; a held object's offset).
    fn index_base_const(&self, base: Reg) -> Option<u64> {
        match self.known.get(base.0 as usize) {
            Some(Some(Known::Frame(o) | Known::Const(_, o) | Known::Inst(o))) => Some(*o),
            Some(Some(Known::Heap(Some(o)))) => self.const_of(o.off).map(|k| k as u64),
            _ => None,
        }
        .filter(|&c| c <= 0xffff_ffff)
    }

    /// The low 32 bits of `a`, as an i64.
    fn lo32(&mut self, a: Value) -> Value {
        let l = self.b.ins().ireduce(I32, a);
        self.b.ins().uextend(I64, l)
    }

    fn c32(&mut self, v: u32) -> Value {
        self.b.ins().iconst(I32, i64::from(v))
    }

    /// The id of function `g` as an `I32`: a constant, or for a copy of a subprogram the address
    /// of its id symbol (`Jit::slot`), which the linker sets for this run.
    fn fid(&mut self, g: FuncId) -> Value {
        match self.imp.ids.get(&g).copied() {
            Some(fr) => {
                let a = self.b.ins().func_addr(I64, fr);
                self.b.ins().ireduce(I32, a)
            }
            None => self.c32(g.0),
        }
    }

    fn ld(&mut self, r: Reg) -> Value {
        if let Some(Some(Known::Int(v))) = self.known.get(r.0 as usize) {
            let v = *v;
            return self.c64(v);
        }
        if self.nat.is_some() {
            return self.var_ld(r);
        }
        if let Some(Some(v)) = self.cache.get(r.0 as usize) {
            return *v;
        }
        let v = self.b.ins().load(I64, self.rf, self.regs, r.0 as i32 * 8);
        self.cache[r.0 as usize] = Some(v);
        v
    }

    /// Register `r` of a variant: an address the interpreter preloads is made where it is used,
    /// the rest is a variable.
    fn var_ld(&mut self, r: Reg) -> Value {
        // A constant defined once is the interpreter's preload: its value wherever it is used,
        // also on a path that did not run the definition.
        if let Some(c) = self.fixed.get(r.0 as usize).copied().flatten() {
            return self.c64(c);
        }
        match self.pre.get(r.0 as usize).copied().flatten() {
            Some((AddrSpace::Frame, off)) => {
                let hi = self.frame_hi.expect("variant");
                self.b.ins().bor_imm_s(hi, i64::from(off))
            }
            Some((sp, off)) => {
                let a = addr_const(sp, off).expect("preload");
                self.c64(a as i64)
            }
            None => self.b.use_var(self.vars[r.0 as usize]),
        }
    }

    /// The address an `AddrOf` of `space` and `off` makes, `a` its `addr_const`.
    fn addr_value(&mut self, f: &Func, space: AddrSpace, off: u32, a: u64) -> Value {
        if space != AddrSpace::Frame {
            return self.c64(a as i64);
        }
        if let Some((i, o)) = yavs_ir::frame_object_addr(f, off) {
            let hi = u64::from(space::FRAME) << 29 | u64::from(i);
            return self.c64((hi << 32 | u64::from(o)) as i64);
        }
        let hi = match &self.nat {
            Some(n) => {
                let d = n.depth;
                self.b.ins().bor_imm_s(d, i64::from(space::FRAME) << 29)
            }
            None => self.mem_ld(MEM_FRAME),
        };
        let hi = self.b.ins().ishl_imm_s(hi, 32);
        self.b.ins().bor_imm_s(hi, a as i64)
    }

    fn st(&mut self, r: Reg, v: Value) {
        if self.nat.is_some() {
            self.b.def_var(self.vars[r.0 as usize], v);
            return;
        }
        let k = r.0 as usize;
        self.cache[k] = Some(v);
        if self.preset[k] {
            return;
        }
        if self.defer && (!self.keep[k] || self.short.get(self.pc as usize) == Some(&true)) {
            if !self.fresh.contains(&r.0) {
                self.fresh.push(r.0);
            }
            return;
        }
        self.b.ins().store(self.rf, v, self.regs, r.0 as i32 * 8);
        self.pend[k] = None;
    }

    fn ldf(&mut self, r: Reg) -> Value {
        let v = self.ld(r);
        self.b.ins().bitcast(F64, MemFlagsData::new(), v)
    }

    fn stf(&mut self, r: Reg, v: Value) {
        let v = self.b.ins().bitcast(I64, MemFlagsData::new(), v);
        self.st(r, v)
    }

    fn mem_ld(&mut self, field: u64) -> Value {
        self.b.ins().load(I64, self.mf, self.mem, field as i32)
    }

    fn mem_st(&mut self, field: u64, v: Value) {
        self.b.ins().store(self.mf, v, self.mem, field as i32);
    }

    /// The prologue of a native-frame variant: zeroed slots (as a frame the interpreter pushes),
    /// the arguments stored into their parameter slots.
    fn native_entry(&mut self, f: &Func, args: &[Value], ups: &[(u8, bool)]) -> Result<(), String> {
        let slots = match &self.nat {
            Some(n) => n.slots,
            None => return Ok(()),
        };
        // Callees reach these slots through their frame index (`Mem::nslots`).
        let depth = self.nat.as_ref().map_or(self.regs, |n| n.depth);
        let tab = self.mem_ld(MEM_NSLOTS);
        let eo = self.b.ins().imul_imm_s(depth, 16);
        let ent = self.b.ins().iadd(tab, eo);
        let closed = self.nat.as_ref().and_then(|n| n.closed.clone());
        let svars: Vec<(u32, Width, Variable)> = self
            .nat
            .as_ref()
            .map(|n| n.svars.clone())
            .unwrap_or_default();
        // The slots start zeroed, as in a pushed frame; the registers do not (every register is
        // written before it is read, as in the LLVM tier's native frames). A closed frame is not
        // registered (length 0, so a stale entry of an earlier frame at this depth is never read)
        // and only the bytes in use that are not variables are zeroed.
        let z = self.c64(0);
        match &closed {
            Some(ranges) => {
                self.b.ins().store(MemFlagsData::trusted(), z, ent, 8);
                for (lo, hi) in gaps(ranges, &svars) {
                    self.zero_range(slots, lo, hi);
                }
            }
            None => {
                self.b.ins().store(MemFlagsData::trusted(), slots, ent, 0);
                let fl = self.c64(i64::from(f.frame));
                self.b.ins().store(MemFlagsData::trusted(), fl, ent, 8);
                self.zero_range(slots, 0, u64::from(f.frame));
            }
        }
        for &(_, _, v) in &svars {
            self.b.def_var(v, z);
        }
        // The registers the interpreter preloads (`fixed_consts`, `Gen::pre`) are made where they
        // are used and stored where the frame is recorded.
        let cells = args;
        let mut args = args.iter();
        for p in &f.params {
            let off = p.slot as i32;
            let Some(&v) = args.next() else {
                return Err("missing argument cell".into());
            };
            if let Some(&(_, w, var)) = svars.iter().find(|s| s.0 == p.slot) {
                let c = canon(&mut self.b, w, v);
                self.b.def_var(var, c);
                continue;
            }
            match p.width {
                Width::B1 => {
                    self.b.ins().istore8(self.gf, v, slots, off);
                }
                Width::B4 => {
                    self.b.ins().istore32(self.gf, v, slots, off);
                }
                Width::B8 => {
                    self.b.ins().store(self.gf, v, slots, off);
                }
                // A signal reference takes two cells, stored as the interpreter's push does.
                Width::Sig => {
                    self.b.ins().store(self.gf, v, slots, off);
                    let Some(&w) = args.next() else {
                        return Err("missing argument cell".into());
                    };
                    self.b.ins().store(self.gf, w, slots, off + 8);
                }
            }
        }
        // Where the address parameters point (`yavs_rt_region`), held for the activation.
        let stable = stable_activation(f);
        for pa in hold_addrs(f) {
            let Some(&a) = cells.get(pa.cell) else {
                return Err("missing argument cell".into());
            };
            let ss = self.b.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                16,
                3,
            ));
            let held = Held {
                ss,
                val: None,
                write: pa.write,
                addr: a,
                flags: u32::from(pa.write) | u32::from(stable) << 1 | 8,
            };
            let val = self.hold_resolve(held, stable, depth);
            self.pres.push(Held { val, ..held });
        }
        // The frames of enclosing subprograms, by the address of their first byte. Their static
        // links are tested here once (`AddrOf Up` then needs no test): without one the interpreter
        // runs the call.
        for &(d, write) in ups {
            let link = self.nat.as_ref().map(|n| n.up[usize::from(d - 1)]);
            let Some(link) = link else { break };
            let known = self.b.ins().icmp_imm_s(IntCC::NotEqual, link, -1);
            let (go, out) = (self.b.create_block(), self.b.create_block());
            self.b.set_cold_block(out);
            self.brif_split(known, go, out);
            self.b.switch_to_block(out);
            self.leave_at(0);
            self.b.switch_to_block(go);
            let a = self.b.ins().ishl_imm_s(link, 32);
            let ss = self.b.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                16,
                3,
            ));
            let held = Held {
                ss,
                val: None,
                write,
                addr: a,
                flags: u32::from(write) | u32::from(stable) << 1 | 8,
            };
            let val = self.hold_resolve(held, stable, depth);
            self.ups[usize::from(d - 1)] = Some(self.pres.len() as u16);
            self.pres.push(Held { val, ..held });
        }
        // Package data, by its first byte's address (it never moves).
        for (k, write) in hold_pkgs(f) {
            let Some(at) = addr_const(AddrSpace::Pkg(k), 0) else {
                continue;
            };
            let a = self.c64(at as i64);
            let ss = self.b.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                16,
                3,
            ));
            let held = Held {
                ss,
                val: None,
                write,
                addr: a,
                flags: u32::from(write) | u32::from(stable) << 1 | 8,
            };
            let val = self.hold_table(held, at >> 32, stable, depth);
            self.pkgs.push((k, self.pres.len() as u16));
            self.pres.push(Held { val, ..held });
        }
        if !self.pres.is_empty() && !stable {
            let ss = self.b.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                8,
                3,
            ));
            let g = self.mem_ld(MEM_HEAP_GEN);
            self.b.ins().stack_store(I64, g, ss, 0);
            self.hold_gen = Some(ss);
        }
        Ok(())
    }

    /// Fill a held region at a native frame's entry: inline for what needs no callback (a composite
    /// variable of the root frame, a native caller's slots, an object of the table), nothing for
    /// what is not held (`Mem::region`), else `yavs_rt_region`.
    fn hold_resolve(&mut self, h: Held, stable: bool, depth: Value) -> Option<(Value, Value)> {
        let a = h.addr;
        let done = self.b.create_block();
        let val = stable.then(|| {
            (
                self.b.append_block_param(done, I64),
                self.b.append_block_param(done, I64),
            )
        });
        let call = self.b.create_block();
        self.b.set_cold_block(call);
        let (fobj, other) = (self.b.create_block(), self.b.create_block());
        let hi = self.b.ins().ushr_imm_s(a, 32);
        // A stable activation holds the interpreter's top frame (`Mem::region`): tested first, the
        // frame of a frame-mode caller.
        if stable {
            let (topb, next) = (self.b.create_block(), self.b.create_block());
            let fh = self.mem_ld(MEM_FRAME);
            let is = self.b.ins().icmp(IntCC::Equal, hi, fh);
            self.brif_split(is, topb, next);
            self.b.switch_to_block(topb);
            let (ptr, len) = (self.mem_ld(MEM_SLOTS), self.mem_ld(MEM_SLOTS_LEN));
            self.hold_store(h, ptr, len, done);
            self.b.switch_to_block(next);
        }
        let top = self.b.ins().ushr_imm_s(hi, 28);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, top, 1);
        self.brif_split(is, fobj, other);
        self.b.switch_to_block(fobj);
        let start = self.b.ins().ushr_imm_s(hi, 12);
        let start = self.b.ins().band_imm_s(start, 0xffff);
        let start = self.b.ins().ishl_imm_s(start, 3);
        let len = self.b.ins().band_imm_s(hi, 0xfff);
        let len = self.b.ins().ishl_imm_s(len, 3);
        let root = self.mem_ld(MEM_ROOT_SLOTS);
        let ptr = self.b.ins().iadd(root, start);
        self.hold_store(h, ptr, len, done);
        self.b.switch_to_block(other);
        let is_fr = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, a, 1 << (32 + 29));
        let (fr, nf) = (self.b.create_block(), self.b.create_block());
        self.brif_split(is_fr, fr, nf);
        self.b.switch_to_block(fr);
        let (up, rest) = (self.b.create_block(), self.b.create_block());
        let tp = self.mem_ld(MEM_FRAME_IDX);
        let above = self.b.ins().icmp(IntCC::UnsignedGreaterThan, hi, tp);
        let below = self.b.ins().icmp(IntCC::UnsignedLessThan, hi, depth);
        let between = self.b.ins().band(above, below);
        self.brif_split(between, up, rest);
        self.b.switch_to_block(up);
        let tab = self.mem_ld(MEM_NSLOTS);
        let eo = self.b.ins().imul_imm_s(hi, 16);
        let ent = self.b.ins().iadd(tab, eo);
        let ptr = self.b.ins().load(I64, MemFlagsData::trusted(), ent, 0);
        let len = self.b.ins().load(I64, MemFlagsData::trusted(), ent, 8);
        self.hold_store(h, ptr, len, done);
        self.b.switch_to_block(rest);
        // The root frame by its own address: its slots when the view has them, else the
        // callback's, as is whatever a stable activation holds besides.
        let (none, nb) = (self.b.create_block(), self.b.create_block());
        let root_hi = self.b.ins().icmp_imm_s(IntCC::Equal, hi, 0);
        let root = self.b.create_block();
        self.brif_split(root_hi, root, if stable { call } else { none });
        self.b.switch_to_block(root);
        let len = self.mem_ld(MEM_ROOT_LEN);
        let has = self.b.ins().icmp_imm_s(IntCC::NotEqual, len, 0);
        let slots = self.b.create_block();
        self.brif_split(has, slots, call);
        self.b.switch_to_block(slots);
        let ptr = self.mem_ld(MEM_ROOT_SLOTS);
        self.hold_store(h, ptr, len, done);
        self.b.switch_to_block(none);
        let z = self.c64(0);
        self.hold_store(h, z, z, done);
        self.b.switch_to_block(nf);
        let is_t = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, hi, i64::from(space::TEMP) << 29);
        self.brif_split(is_t, if stable { call } else { none }, nb);
        self.b.switch_to_block(nb);
        // Instance data (for reading) is the view's.
        let inst_view = (!h.write).then(|| {
            let (view, tab) = (self.b.create_block(), self.b.create_block());
            let is_i = self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, hi, i64::from(space::INST) << 29);
            self.brif_split(is_i, view, tab);
            self.b.switch_to_block(tab);
            view
        });
        let (ent, want) = self.obj_key(hi);
        let ehi = self.b.ins().load(I64, self.mf, ent, MEM_OBJS as i32);
        let mut hit = self.b.ins().icmp(IntCC::Equal, ehi, want);
        if h.write {
            let w = self
                .b
                .ins()
                .load(I64, self.mf, ent, (MEM_OBJS + OBJ_W) as i32);
            let w = self.b.ins().icmp_imm_s(IntCC::NotEqual, w, 0);
            hit = self.b.ins().band(hit, w);
        }
        let obj = self.b.create_block();
        self.brif_split(hit, obj, call);
        self.b.switch_to_block(obj);
        let (ptr, len) = self.ent_obj(ent);
        self.hold_store(h, ptr, len, done);
        if let Some(view) = inst_view {
            self.b.switch_to_block(view);
            let (ptr, len) = (self.mem_ld(MEM_INST), self.mem_ld(MEM_INST_LEN));
            self.hold_store(h, ptr, len, done);
        }
        self.b.switch_to_block(call);
        self.hold_call(h, depth);
        if stable {
            let ptr = self.b.ins().stack_load(I64, I64, h.ss, 0);
            let len = self.b.ins().stack_load(I64, I64, h.ss, 8);
            self.b
                .ins()
                .jump(done, &[BlockArg::Value(ptr), BlockArg::Value(len)]);
        } else {
            self.b.ins().jump(done, &[]);
        }
        self.b.switch_to_block(done);
        val
    }

    /// `hold_resolve` of an object of the table at the constant high half `hi` (package data):
    /// its entry inline, else `yavs_rt_region`.
    fn hold_table(
        &mut self,
        h: Held,
        hi: u64,
        stable: bool,
        depth: Value,
    ) -> Option<(Value, Value)> {
        let done = self.b.create_block();
        let val = stable.then(|| {
            (
                self.b.append_block_param(done, I64),
                self.b.append_block_param(done, I64),
            )
        });
        let (obj, call) = (self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(call);
        let w = self.mem_ld(MEM_KEYS + 8 * (hi >> 29 & 7));
        let eo = self.b.ins().bxor_imm_s(w, (hi << OBJ_SHIFT) as i64);
        let eo = self.b.ins().band_imm_s(eo, KEY_OFF as i64);
        let ent = self.b.ins().iadd(self.mem, eo);
        let ehi = self.b.ins().load(I64, self.mf, ent, MEM_OBJS as i32);
        let tk = self.b.ins().band_imm_s(w, !KEY_OFF as i64);
        let want = self.b.ins().bor_imm_s(tk, hi as i64);
        let mut hit = self.b.ins().icmp(IntCC::Equal, ehi, want);
        if h.write {
            let w = self
                .b
                .ins()
                .load(I64, self.mf, ent, (MEM_OBJS + OBJ_W) as i32);
            let w = self.b.ins().icmp_imm_s(IntCC::NotEqual, w, 0);
            hit = self.b.ins().band(hit, w);
        }
        self.brif_split(hit, obj, call);
        self.b.switch_to_block(obj);
        let (ptr, len) = self.ent_obj(ent);
        self.hold_store(h, ptr, len, done);
        self.b.switch_to_block(call);
        self.hold_call(h, depth);
        if stable {
            let ptr = self.b.ins().stack_load(I64, I64, h.ss, 0);
            let len = self.b.ins().stack_load(I64, I64, h.ss, 8);
            self.b
                .ins()
                .jump(done, &[BlockArg::Value(ptr), BlockArg::Value(len)]);
        } else {
            self.b.ins().jump(done, &[]);
        }
        self.b.switch_to_block(done);
        val
    }

    /// The pair of a held region to the join of `hold_resolve`: its parameters in a stable
    /// activation, else the stack slot.
    fn hold_store(&mut self, h: Held, ptr: Value, len: Value, done: Block) {
        if self.b.func.dfg.num_block_params(done) == 2 {
            self.b
                .ins()
                .jump(done, &[BlockArg::Value(ptr), BlockArg::Value(len)]);
        } else {
            self.b.ins().stack_store(I64, ptr, h.ss, 0);
            self.b.ins().stack_store(I64, len, h.ss, 8);
            self.b.ins().jump(done, &[]);
        }
    }

    fn hold_call(&mut self, h: Held, depth: Value) {
        let out = self.b.ins().stack_addr(I64, h.ss, 0);
        let fl = self.c32(h.flags);
        self.b.ins().call(
            self.imp.cold_region,
            &[self.env, self.mem, h.addr, depth, fl, out],
        );
    }

    /// After an instruction that may have freed or changed a heap object (`holds_over`): ask again
    /// for the regions when a heap changed. Everything else a region holds stays where it is for
    /// as long as this frame lives: a native caller's slots, the root frame, instance data,
    /// packages, constants. Those that move are never held over a call (`Mem::region`).
    fn hold_recheck(&mut self) {
        let Some(ss) = self.hold_gen else { return };
        if hold_mutant() {
            return;
        }
        let g = self.mem_ld(MEM_HEAP_GEN);
        let old = self.b.ins().stack_load(I64, I64, ss, 0);
        let same = self.b.ins().icmp(IntCC::Equal, g, old);
        let (again, go) = (self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(again);
        self.brif_split(same, go, again);
        self.b.switch_to_block(again);
        self.b.ins().stack_store(I64, g, ss, 0);
        let depth = self.nat.as_ref().map(|n| n.depth).expect("nat");
        for h in self.pres.clone() {
            self.hold_call(h, depth);
        }
        self.b.ins().jump(go, &[]);
        self.b.switch_to_block(go);
    }

    /// Zero the bytes `lo..hi` of the slots.
    fn zero_range(&mut self, slots: Value, lo: u64, hi: u64) {
        if hi <= lo {
            return;
        }
        let z = self.c64(0);
        if hi - lo <= 128 {
            let mut at = lo;
            while at < hi {
                let rest = hi - at;
                // Aligned words where the range allows, bytes at its edges.
                if at.is_multiple_of(8) && rest >= 8 {
                    self.b.ins().store(self.gf, z, slots, at as i32);
                    at += 8;
                } else if at.is_multiple_of(4) && rest >= 4 {
                    self.b.ins().istore32(self.gf, z, slots, at as i32);
                    at += 4;
                } else {
                    self.b.ins().istore8(self.gf, z, slots, at as i32);
                    at += 1;
                }
            }
        } else {
            let p = self.b.ins().iadd_imm_s(slots, lo as i64);
            let n = self.c64((hi - lo) as i64);
            self.b.ins().call(self.imp.zero, &[p, n]);
        }
    }

    /// Record the native frame at `pc` for the interpreter (`yavs_rt_deopt`): the callback copies
    /// its registers from the register array, its slots are copied to the buffer it hands out.
    fn record_frame(&mut self, f: &Func, pc: Value) {
        let Some(n) = &self.nat else { return };
        let (func, nregs, slots, link) = (n.func, n.nregs, n.slots, n.up[0]);
        // The registers the interpreter preloads: constants and frame addresses, the same at
        // every exit (`leave_at` stores the others).
        for r in 0..self.vars.len() {
            let v = match (self.fixed[r], self.pre[r]) {
                (Some(c), _) => self.c64(c),
                (None, Some(_)) => self.var_ld(Reg(r as u32)),
                _ => continue,
            };
            self.b.ins().store(self.rf, v, self.regs, r as i32 * 8);
        }
        // Slot variables go back to the slots (closed frames).
        let svars: Vec<(u32, Width, Variable)> = self
            .nat
            .as_ref()
            .map(|n| n.svars.clone())
            .unwrap_or_default();
        for (o, w, var) in svars {
            let v = self.b.use_var(var);
            match w {
                Width::B1 => self.b.ins().istore8(self.gf, v, slots, o as i32),
                Width::B4 => self.b.ins().istore32(self.gf, v, slots, o as i32),
                _ => self.b.ins().store(self.gf, v, slots, o as i32),
            };
        }
        let tb = self.nat_temp_base();
        let fu = self.fid(FuncId(func));
        let nr = self.c64(nregs as i64);
        let sl = self.c64(i64::from(f.frame));
        let regs = self.regs;
        self.b.ins().call(
            self.imp.deopt,
            &[self.env, self.mem, fu, pc, tb, nr, sl, link, regs],
        );
        if f.frame > 0 {
            let c = self.b.ins().call(self.imp.deopt_slots, &[self.env]);
            let sb = self.b.inst_results(c)[0];
            // A closed frame hands over the bytes in use; the buffer is zero elsewhere.
            let closed = self.nat.as_ref().and_then(|n| n.closed.clone());
            match closed {
                Some(ranges) => {
                    for (lo, hi) in ranges {
                        let d = self.b.ins().iadd_imm_s(sb, lo as i64);
                        let sp = self.b.ins().iadd_imm_s(slots, lo as i64);
                        let n = self.c64((hi - lo) as i64);
                        self.b.ins().call(self.imp.mov, &[d, sp, n]);
                    }
                }
                None => {
                    let fb = self.c64(i64::from(f.frame));
                    self.b.ins().call(self.imp.mov, &[sb, slots, fb]);
                }
            }
        }
    }

    /// `Inst::Call` of a function that runs on native frames: a call one frame deeper (direct when
    /// the variant is in this module, else through `Mem::ntab`, which a generator publishes its
    /// variants in), with no frame in the interpreter; the frame is materialised (this one, if
    /// native) when the depth limit or the native stack is near, when the callee has no code yet
    /// and when it cannot finish (`Mem::ndeopt` after the call).
    #[allow(clippy::too_many_arguments)]
    fn native_call(
        &mut self,
        pc: u32,
        inst: &Inst,
        caller: FuncId,
        f: &Func,
        nr: NatRef,
        callee: FuncId,
        g: &Func,
        args: yavs_ir::Regs,
        dst: Option<Reg>,
        obj: Option<Reg>,
        memo: Option<Option<MemoShape>>,
    ) {
        let (slow, join) = self.slow_path(pc, inst);
        // A protected call: the process must be allowed the shared state (else the interpreter's
        // error), and the callee allocates in the shared heap when the object is there
        // (`Machine::call_prot`).
        let flags = self.mem_ld(MEM_FLAGS);
        if let Some(o) = obj {
            let serial = self
                .b
                .ins()
                .band_imm_s(flags, yavs_interp::TIER_SERIAL as i64);
            let allowed = self.b.ins().icmp_imm_s(IntCC::NotEqual, serial, 0);
            self.guard(allowed, slow);
            let ov = self.ld(o);
            let tag = self.b.ins().ushr_imm_s(ov, 56);
            let shared =
                self.b
                    .ins()
                    .icmp_imm_s(IntCC::Equal, tag, i64::from(yavs_interp::SHARED_TAG));
            let shared = self.b.ins().uextend(I64, shared);
            let inner = self.b.ins().bor(flags, shared);
            self.mem_st(MEM_FLAGS, inner);
        }
        let depth = match &self.nat {
            Some(n) => n.depth,
            None => self.mem_ld(MEM_FRAME_IDX),
        };
        let d1 = self.b.ins().iadd_imm_s(depth, 1);
        let max = self.mem_ld(MEM_MAX_DEPTH);
        // `TierFrame::max_depth` is below what the address format and `Mem::nslots` allow.
        let mut okc = self.b.ins().icmp(IntCC::UnsignedLessThan, d1, max);
        // Native stack is left (`NEST_STACK`).
        let sp = self.b.ins().get_stack_pointer(I64);
        let lo = self.mem_ld(MEM_STACK_LO);
        let room = self.b.ins().icmp(IntCC::UnsignedGreaterThan, sp, lo);
        okc = self.b.ins().band(okc, room);
        // Through the table: nothing there yet (null) is a materialised frame.
        let target = match nr.fr {
            Some(_) => None,
            None => {
                let tab = self.mem_ld(MEM_NTAB);
                let at = match self.imp.ids.get(&callee).copied() {
                    Some(fr) => {
                        let id = self.b.ins().func_addr(I64, fr);
                        let off = self.b.ins().ishl_imm_s(id, 3);
                        let p = self.b.ins().iadd(tab, off);
                        self.b.ins().load(I64, MemFlagsData::trusted(), p, 0)
                    }
                    None => self.b.ins().load(
                        I64,
                        MemFlagsData::trusted(),
                        tab,
                        (u64::from(callee.0) * 8) as i32,
                    ),
                };
                let set = self.b.ins().icmp_imm_s(IntCC::NotEqual, at, 0);
                okc = self.b.ins().band(okc, set);
                Some(at)
            }
        };
        self.guard(okc, slow);
        let mut cargs = vec![self.env, self.mem, d1];
        if let Some(p) = g.parent {
            // The enclosing frames: the caller's own frame when it encloses the callee, else
            // those its own static links name.
            let up = |s: &mut Self, k: usize| match &s.nat {
                Some(n) => n.up[k],
                None => s.mem_ld(MEM_UP + 8 * k as u64),
            };
            let (u1, u2) = if p == caller {
                let own = match &self.nat {
                    Some(n) => self
                        .b
                        .ins()
                        .bor_imm_s(n.depth, i64::from(space::FRAME) << 29),
                    None => self.mem_ld(MEM_FRAME),
                };
                (own, up(self, 0))
            } else {
                (up(self, 0), up(self, 1))
            };
            debug_assert!(f.parent == Some(p) || p == caller);
            let known = self.b.ins().icmp_imm_s(IntCC::NotEqual, u1, -1);
            self.guard(known, slow);
            cargs.extend([u1, u2]);
        }
        if let Some(o) = obj {
            cargs.push(self.ld(o));
        }
        let rs = f.regs(args).unwrap_or(&[]).to_vec();
        for (r, p) in rs
            .iter()
            .zip(g.params.iter().skip(usize::from(obj.is_some())))
        {
            cargs.push(self.ld(*r));
            if p.width == Width::Sig {
                cargs.push(self.ld(Reg(r.0 + 1)));
            }
        }
        // The memo of pure calls (`TierHost::memo_probe`): a hit is the result, a miss makes the
        // call and keeps its result below.
        let memo = memo.map(|shape| {
            let n = rs.len();
            let slot = |s: &mut Self, bytes: u32| {
                let ss = s.b.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    bytes,
                    3,
                ));
                s.b.ins().stack_addr(I64, ss, 0)
            };
            let (buf, out) = (slot(self, n as u32 * 8), slot(self, 16));
            let dep = match &self.nat {
                Some(n) => n.depth,
                None => self.c64(NATIVE_FRAME_MODE as i64),
            };
            let merge = self.b.create_block();
            self.b.append_block_param(merge, I64);
            if let Some(sh) = shape {
                let probe = self.b.create_block();
                // The inline probe's values do not reach the host's probe or the merge.
                let (cache, slots) = (self.cache.clone(), self.slots);
                self.memo_inline(callee, &rs, &sh, (buf, dep), merge, probe);
                (self.cache, self.slots) = (cache, slots);
                self.b.switch_to_block(probe);
            }
            for (k, r) in rs.iter().enumerate() {
                let v = self.ld(*r);
                self.b
                    .ins()
                    .store(MemFlagsData::trusted(), v, buf, (k * 8) as i32);
            }
            let (cv, nv) = (self.fid(callee), self.c32(n as u32));
            let c = self
                .b
                .ins()
                .call(self.imp.memo, &[self.env, self.mem, cv, buf, nv, dep, out]);
            let st = self.b.inst_results(c)[0];
            let (hit, go) = (self.b.create_block(), self.b.create_block());
            let is_hit = self.b.ins().icmp_imm_s(IntCC::Equal, st, 1);
            self.brif_split(is_hit, hit, go);
            self.b.switch_to_block(hit);
            let hv = self.b.ins().load(I64, MemFlagsData::trusted(), out, 0);
            self.b.ins().jump(merge, &[BlockArg::Value(hv)]);
            self.b.switch_to_block(go);
            (st, buf, out, dep, n, merge)
        });
        let call = match (nr.fr, target) {
            (Some(fr), _) => self.b.ins().call(fr, &cargs),
            (None, Some(at)) => {
                let sig = self.b.import_signature(native_sig(self.imp.cc, g));
                self.b.ins().call_indirect(sig, at, &cargs)
            }
            (None, None) => unreachable!("an indirect call has its address"),
        };
        let val = self.b.inst_results(call)[0];
        if obj.is_some() {
            self.mem_st(MEM_FLAGS, flags);
        }
        // The callee recorded its frames and unwound (`yavs_rt_deopt`).
        let nd = self.mem_ld(MEM_NDEOPT);
        let (out, cont) = (self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(out);
        self.brif_split(nd, out, cont);
        self.b.switch_to_block(out);
        if self.nat.is_some() {
            // This frame is recorded too, at its call.
            self.leave_at(pc);
        } else {
            let pcv = self.c32(pc);
            let c = self
                .b
                .ins()
                .call(self.imp.deopt_end, &[self.env, self.mem, pcv]);
            let r = self.b.inst_results(c)[0];
            self.leave(r);
        }
        self.b.switch_to_block(cont);
        let val = match memo {
            Some((st, buf, out, dep, n, merge)) => {
                let (keep, after) = (self.b.create_block(), self.b.create_block());
                let miss = self.b.ins().icmp_imm_s(IntCC::Equal, st, 2);
                self.brif_split(miss, keep, after);
                self.b.switch_to_block(keep);
                self.b.ins().store(MemFlagsData::trusted(), val, out, 0);
                let (cv, nv) = (self.fid(callee), self.c32(n as u32));
                self.b.ins().call(
                    self.imp.memo_keep,
                    &[self.env, self.mem, cv, buf, nv, dep, out],
                );
                self.b.ins().jump(after, &[]);
                self.b.switch_to_block(after);
                self.b.ins().jump(merge, &[BlockArg::Value(val)]);
                self.b.switch_to_block(merge);
                self.clear();
                self.b.block_params(merge)[0]
            }
            None => val,
        };
        if let Some(d) = dst {
            self.st(d, val);
        }
        self.join(join);
    }

    /// The memo of pure calls probed by compiled code itself (`docs/decisions.md` "Memo of pure
    /// calls: the probe in compiled code"): the process's table of `callee`
    /// (`TierFrame::pmemo`), the key's words hashed and compared as the host does
    /// (`pmemo::hash`), a hit's result to `merge`; anything else goes to `probe`, the host's
    /// probe, before any effect. `chk` is the argument buffer and depth `yavs_rt_memo_holds`
    /// takes in debug builds.
    fn memo_inline(
        &mut self,
        callee: FuncId,
        rs: &[Reg],
        sh: &MemoShape,
        chk: (Value, Value),
        merge: Block,
        probe: Block,
    ) {
        let tf = MemFlagsData::trusted();
        // Bytes of a slot: an allocation of single bytes.
        let bf = MemFlagsData::new().with_notrap();
        // Tests are joined into few branches (no `brif_split`): every block costs compile time
        // at each call site, and the probe is short.
        let test = |s: &mut Self, c: Value| {
            let go = s.b.create_block();
            s.b.ins().brif(c, go, &[], probe, &[]);
            s.b.switch_to_block(go);
        };
        let dir = self.mem_ld(MEM_PMEMO);
        let has = self.b.ins().icmp_imm_s(IntCC::NotEqual, dir, 0);
        test(self, has);
        // A copy of a subprogram has its id only through its symbol (`fid`): its entry is found
        // at run time, so stored code stays right in a run that numbers the copies otherwise.
        let (eb, ent, mine) = if self.imp.ids.contains_key(&callee) {
            let id = self.fid(callee);
            let id = self.b.ins().uextend(I64, id);
            let k = self.b.ins().urem_imm_u(id, yavs_interp::MEMO_DIR as i64);
            let off = self
                .b
                .ins()
                .imul_imm_s(k, yavs_interp::MEMO_ENT_SIZE as i64);
            let at = self.b.ins().iadd(dir, off);
            let fv = self.b.ins().load(
                I64,
                tf,
                at,
                (yavs_interp::MEMO_DIR_ENTS + MEMO_ENT_FUNC) as i32,
            );
            let mine = self.b.ins().icmp(IntCC::Equal, fv, id);
            (at, yavs_interp::MEMO_DIR_ENTS as i32, mine)
        } else {
            let ent = (yavs_interp::MEMO_DIR_ENTS
                + callee.0 as usize % yavs_interp::MEMO_DIR * yavs_interp::MEMO_ENT_SIZE)
                as i32;
            let fv = self.b.ins().load(I64, tf, dir, ent + MEMO_ENT_FUNC as i32);
            let mine = self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, fv, i64::from(callee.0));
            (dir, ent, mine)
        };
        // No function went off for all since the table was shown (`Pre::memo_off`).
        let offp = self.b.ins().load(I64, tf, dir, MEMO_DIR_OFF_AT as i32);
        let off = self.b.ins().load(I64, MemFlagsData::new(), offp, 0);
        let seen = self.b.ins().load(I64, tf, dir, MEMO_DIR_OFF_SEEN as i32);
        let same = self.b.ins().icmp(IntCC::Equal, off, seen);
        let ok = self.b.ins().band(mine, same);
        test(self, ok);
        // The key, as `Machine::memo_key` makes it: a scalar's word; a flat logic array's left,
        // right and direction words and its one plane block (1 to 64 elements; the 32 bytes are
        // read whatever the length, which is tested with the slot below).
        let mut words = Vec::new();
        let mut fits = None;
        let mut at = 0;
        for &flat in &sh.flat {
            if !flat {
                words.push(self.ld(rs[at]));
                at += 1;
                continue;
            }
            let (data, l, r, d) = (
                self.ld(rs[at]),
                self.ld(rs[at + 1]),
                self.ld(rs[at + 2]),
                self.ld(rs[at + 3]),
            );
            let down = self.b.ins().icmp_imm_s(IntCC::Equal, d, 1);
            let hi = self.b.ins().select(down, l, r);
            let lo = self.b.ins().select(down, r, l);
            let span = self.b.ins().isub(hi, lo);
            let f = self
                .b
                .ins()
                .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, span, 63);
            fits = Some(match fits {
                Some(x) => self.b.ins().band(x, f),
                None => f,
            });
            let p = self.host(data, Some(rs[at]), Op::C(0), Op::C(32), false, probe);
            words.extend([l, r, d]);
            for k in 0..4 {
                let w = self.b.ins().load(I64, self.gf, p, k * 8);
                words.push(w);
            }
            at += 4;
        }
        let klen = 8 * words.len() as i64;
        let mut h = self.c64(klen);
        for &w in &words {
            let x = self.b.ins().rotl_imm_s(h, 5);
            let x = self.b.ins().bxor(x, w);
            h = self.b.ins().imul_imm_s(x, MEMO_K as i64);
        }
        let x = self.b.ins().rotl_imm_s(h, 5);
        h = self.b.ins().imul_imm_s(x, MEMO_K as i64);
        let tab = self.b.ins().load(I64, tf, eb, ent + MEMO_ENT_TAB as i32);
        // A key's two slots (`pmemo::ways`): the low bits of the hash and its top bits; the
        // second unless the first has the hash. An empty one reads as the directory's `none`
        // (no key matches it), so no branch is taken before the slot's words are compared.
        let mask = self.b.ins().load(I64, tf, eb, ent + MEMO_ENT_MASK as i32);
        let shift = self.b.ins().load(I64, tf, eb, ent + MEMO_ENT_SHIFT as i32);
        let none = self.b.ins().iadd_imm_s(dir, MEMO_DIR_NONE as i64);
        let way = |s: &mut Self, i: Value| {
            let io = s.b.ins().ishl_imm_s(i, 3);
            let sa = s.b.ins().iadd(tab, io);
            let sp = s.b.ins().load(I64, tf, sa, 0);
            s.b.ins().select(sp, sp, none)
        };
        let i0 = self.b.ins().band(h, mask);
        let s0 = way(self, i0);
        let i1 = self.b.ins().ushr(h, shift);
        let s1 = way(self, i1);
        let h0 = self.b.ins().load(I64, tf, s0, MEMO_SLOT_HASH as i32);
        let first = self.b.ins().icmp(IntCC::Equal, h0, h);
        let sp = self.b.ins().select(first, s0, s1);
        let sh_ = self.b.ins().load(I64, tf, sp, MEMO_SLOT_HASH as i32);
        let kl = self.b.ins().load(I64, tf, sp, MEMO_SLOT_KLEN as i32);
        let vl = self.b.ins().load(I64, tf, sp, MEMO_SLOT_VLEN as i32);
        // The hash, then the key's length and whole bytes (the hash only picks the slot); a
        // scalar result has no bytes, a flat one its descriptor and one plane block.
        let x = self.b.ins().bxor(sh_, h);
        let y = self.b.ins().bxor_imm_s(kl, klen);
        let mut diff = self.b.ins().bor(x, y);
        let z = self
            .b
            .ins()
            .bxor_imm_s(vl, if sh.ret_flat { 56 } else { 0 });
        diff = self.b.ins().bor(diff, z);
        // (The slot's bytes are read only once their length is known.)
        let same = self.b.ins().icmp_imm_s(IntCC::Equal, diff, 0);
        test(self, same);
        let kp = self.b.ins().load(I64, tf, sp, MEMO_SLOT_AT as i32);
        let mut diff = self.c64(0);
        for (k, &w) in words.iter().enumerate() {
            let s = self.b.ins().load(I64, bf, kp, (8 * k) as i32);
            let x = self.b.ins().bxor(s, w);
            diff = self.b.ins().bor(diff, x);
        }
        let mut ok = self.b.ins().icmp_imm_s(IntCC::Equal, diff, 0);
        if let Some(f) = fits {
            ok = self.b.ins().band(ok, f);
        }
        test(self, ok);
        let v = if sh.ret_flat {
            let vo = klen as i32;
            let bw: Vec<Value> = (0..7)
                .map(|k| self.b.ins().load(I64, bf, kp, vo + 8 * k))
                .collect();
            let n32 = self.c64(32);
            let (addr, ptr) = self.temp_alloc(n32, probe);
            for (k, &w) in bw[3..].iter().enumerate() {
                self.b.ins().store(self.gf, w, ptr, (8 * k) as i32);
            }
            let rb = self.mem_ld(MEM_RET_BOUNDS);
            for (k, &w) in bw[..3].iter().enumerate() {
                self.b.ins().store(tf, w, rb, (8 * k) as i32);
            }
            addr
        } else {
            self.b.ins().load(I64, tf, sp, MEMO_SLOT_WORD as i32)
        };
        let hits = self.b.ins().load(I64, tf, dir, MEMO_DIR_HITS as i32);
        let hits = self.b.ins().iadd_imm_s(hits, 1);
        self.b.ins().store(tf, hits, dir, MEMO_DIR_HITS as i32);
        if cfg!(debug_assertions) {
            let (buf, dep) = chk;
            for (k, r) in rs.iter().enumerate() {
                let x = self.ld(*r);
                self.b.ins().store(tf, x, buf, (k * 8) as i32);
            }
            let (cv, nv) = (self.fid(callee), self.c32(rs.len() as u32));
            self.b.ins().call(
                self.imp.memo_holds,
                &[self.env, self.mem, cv, buf, nv, dep, v],
            );
        }
        self.b.ins().jump(merge, &[BlockArg::Value(v)]);
    }

    /// Return `v` (an i32): a jump to the function's exit block.
    fn leave(&mut self, v: Value) {
        self.b.ins().jump(self.exit, &[BlockArg::Value(v)]);
    }

    /// Leave a variant for the interpreter at `pc`: the registers live there go to the register
    /// array the frame is recorded from (`record_frame`), the preloaded ones are stored by the
    /// exit block.
    fn leave_at(&mut self, pc: u32) {
        self.fill_result(pc);
        let pc = self.redirect.get(&pc).copied().unwrap_or(pc);
        if self.nat.is_some() {
            let n = self.vars.len();
            let row: Option<Vec<u64>> = self.live.as_ref().map(|l| l.row(pc as usize).to_vec());
            for r in 0..n {
                let live = row
                    .as_ref()
                    .is_none_or(|w| w.get(r / 64).is_some_and(|x| x >> (r % 64) & 1 != 0));
                let pre = self.pre[r].is_some() || self.fk_int(r);
                if live && !pre {
                    let v = self.b.use_var(self.vars[r]);
                    self.b.ins().store(self.rf, v, self.regs, r as i32 * 8);
                }
            }
        } else {
            // The interpreter re-executes the instruction at its own pc from the registers before
            // it; at another pc it reads this instruction's definitions too.
            let mut rs = self.pend_live(pc);
            if pc != self.pc {
                for &r in &self.fresh {
                    if let Some(v) = self.cache[r as usize] {
                        rs.retain(|x| x.0 != r);
                        rs.push((r, v));
                    }
                }
            }
            self.store_regs(&rs);
        }
        let v = self.c32(pc);
        self.leave(v);
    }

    /// A `LayoutOf` and the read of one word of its layout after it (`fuse_layout`): the word from
    /// the interpreter's layout memo, a `Field`'s address made of it as `Field` does; the
    /// interpreter runs them where the memo declines.
    fn layout_word(
        &mut self,
        prog: &Program,
        pc: u32,
        ty: yavs_ir::TyId,
        desc: Reg,
        fu: LayoutFuse,
    ) {
        let dsz = yavs_ir::Ty::desc_size(&prog.types, ty).expect("fuse_layout") as i64;
        let out = self.b.create_block();
        self.b.set_cold_block(out);
        let d = self.ld(desc);
        let pd = self.host(d, Some(desc), Op::C(0), Op::C(dsz as u64), false, out);
        let go = self.b.create_block();
        // A descriptor of a few dimensions: the word computed here, as `Ty::layout` does.
        let w = if let Some((w, okv)) = self.layout_word_inline(prog, ty, pd, fu.k) {
            let check = self.b.create_block();
            self.brif_split(okv, check, out);
            self.b.switch_to_block(check);
            if layout_check() && LAYOUT_MUTANT.load(Ordering::Relaxed) == 0 {
                let (tyv, dszv, kv) = (self.c32(ty.0), self.c64(dsz), self.c32(fu.k));
                (self.b.ins()).call(self.imp.layout_check, &[self.env, tyv, pd, dszv, kv, w]);
            }
            self.b.ins().jump(go, &[]);
            w
        } else {
            let (tyv, dszv, kv) = (self.c32(ty.0), self.c64(dsz), self.c32(fu.k));
            let c = self
                .b
                .ins()
                .call(self.imp.layout_word, &[self.env, tyv, pd, dszv, kv]);
            let w = self.b.inst_results(c)[0];
            self.clear();
            let declined = self.b.ins().icmp_imm_s(IntCC::Equal, w, -1);
            self.brif_split(declined, out, go);
            w
        };
        self.b.switch_to_block(out);
        self.leave_at(pc);
        self.b.switch_to_block(go);
        let v = match fu.base {
            None => w,
            Some(base) => {
                let a = self.ld(base);
                let lo = self.b.ins().band_imm_u(a, 0xffff_ffff);
                let (sum, o) = self.b.ins().uadd_overflow(lo, w);
                let big = self
                    .b
                    .ins()
                    .icmp_imm_u(IntCC::UnsignedGreaterThan, sum, 0xffff_ffff);
                let bad = self.b.ins().bor(o, big);
                self.exit_if(bad, pc);
                let hi = self.b.ins().band_imm_u(a, !0xffff_ffff);
                self.b.ins().bor(hi, sum)
            }
        };
        self.st(fu.out, v);
    }

    /// Word `k` of the layout of `ty` from the descriptor bytes at `p`, computed in the code
    /// (`dyn_layout`), and whether the interpreter's tests pass; `None` where `ty` is not of that form.
    fn layout_word_inline(
        &mut self,
        prog: &Program,
        ty: yavs_ir::TyId,
        p: Value,
        k: u32,
    ) -> Option<(Value, Value)> {
        let (dims, words) = dyn_layout_shape(prog, ty, 0)?;
        if dims > DYN_LAYOUT_DIMS || k >= words {
            return None;
        }
        let mut okv = self.b.ins().iconst(I8, 1);
        let l = self.dyn_layout(prog, ty, p, &mut 0, &mut okv)?;
        let w = self.dv(l.words[k as usize]);
        note_site(12);
        Some((w, okv))
    }

    /// A `Dv` as a value.
    fn dv(&mut self, x: Dv) -> Value {
        match x {
            Dv::C(c) => self.c64(c as i64),
            Dv::V(v, ..) => v,
        }
    }

    /// `okv` and-ed with "`o` is false" (an overflow flag).
    fn layout_no_overflow(&mut self, okv: &mut Value, o: Value) {
        if layout_mutant(2) {
            return;
        }
        let no = self.b.ins().bxor_imm_s(o, 1);
        *okv = self.b.ins().band(*okv, no);
    }

    /// `x + y`; a test of its overflow only where the bounds do not rule it out; `None` where two
    /// constants overflow.
    fn dv_add(&mut self, okv: &mut Value, x: Dv, y: Dv) -> Option<Dv> {
        if let (Dv::C(a), Dv::C(b)) = (x, y) {
            return Some(Dv::C(a.checked_add(b)?));
        }
        if let (v, Dv::C(0)) | (Dv::C(0), v) = (x, y) {
            return Some(v);
        }
        let ((mx, ax), (my, ay)) = (x.bound(), y.bound());
        let (xv, yv) = (self.dv(x), self.dv(y));
        let max = mx + my;
        let s = if max <= u128::from(u64::MAX) {
            self.b.ins().iadd(xv, yv)
        } else {
            let (s, o) = self.b.ins().uadd_overflow(xv, yv);
            self.layout_no_overflow(okv, o);
            s
        };
        Some(Dv::V(s, max.min(u128::from(u64::MAX)), ax.min(ay)))
    }

    /// `x * y`, as `dv_add`.
    fn dv_mul(&mut self, okv: &mut Value, x: Dv, y: Dv) -> Option<Dv> {
        if let (Dv::C(a), Dv::C(b)) = (x, y) {
            return Some(Dv::C(a.checked_mul(b)?));
        }
        if let (v, Dv::C(1)) | (Dv::C(1), v) = (x, y) {
            return Some(v);
        }
        let ((mx, ax), (my, ay)) = (x.bound(), y.bound());
        let (xv, yv) = (self.dv(x), self.dv(y));
        let max = mx.saturating_mul(my);
        let m = if max <= u128::from(u64::MAX) {
            self.b.ins().imul(xv, yv)
        } else {
            let (m, o) = self.b.ins().umul_overflow(xv, yv);
            self.layout_no_overflow(okv, o);
            m
        };
        let al = ax.saturating_mul(ay).min(1 << 63);
        Some(Dv::V(m, max.min(u128::from(u64::MAX)), al))
    }

    /// `x` rounded up to a multiple of the power of two `a`, as `dv_add`; nothing where `x` is
    /// known to be a multiple of it.
    fn dv_round(&mut self, okv: &mut Value, x: Dv, a: u64) -> Option<Dv> {
        if a <= 1 || x.bound().1 >= a {
            return Some(x);
        }
        Some(match x {
            Dv::C(c) => Dv::C(c.checked_next_multiple_of(a)?),
            x => match self.dv_add(okv, x, Dv::C(a - 1))? {
                Dv::V(v, max, _) => Dv::V(self.b.ins().band_imm_s(v, -(a as i64)), max, a),
                Dv::C(_) => return None,
            },
        })
    }

    /// The layout of `ty` from the descriptor bytes at `p + *at` (`*at` moved past them), as
    /// `Ty::layout` computes it, in code: what the descriptor does not decide is a constant; `okv`
    /// and-ed with its tests (a direction of 0 or 1, no overflow). Only for a type
    /// `dyn_layout_shape` accepts.
    fn dyn_layout(
        &mut self,
        prog: &Program,
        ty: yavs_ir::TyId,
        p: Value,
        at: &mut i64,
        okv: &mut Value,
    ) -> Option<DynLayout> {
        use yavs_ir::Ty;
        let (types, consts) = (&prog.types, &prog.consts);
        if Ty::desc_size(types, ty)? == 0 {
            return Some(fixed_layout(Ty::layout(types, consts, ty, &[]).ok()?.0));
        }
        match types.get(ty)? {
            Ty::Array {
                elem,
                elem_desc,
                dims,
            } => {
                let mut count = Dv::C(1);
                for _ in 0..*dims {
                    let q = self.b.ins().iadd_imm_s(p, *at);
                    let (l, r, dir) = self.dope_words(q);
                    let dir_ok = self
                        .b
                        .ins()
                        .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, dir, 1);
                    let (len, fits) = self.len_of(l, r, dir);
                    if !layout_mutant(1) {
                        *okv = self.b.ins().band(*okv, dir_ok);
                    }
                    // A length of at most 2^32 (no object is larger) bounds what follows, so
                    // only products of several dimensions test their overflow.
                    if !layout_mutant(2) {
                        *okv = self.b.ins().band(*okv, fits);
                    }
                    if !layout_mutant(2) && !layout_mutant(3) {
                        let small = (self.b.ins()).icmp_imm_u(
                            IntCC::UnsignedLessThanOrEqual,
                            len,
                            DYN_LAYOUT_LEN as i64,
                        );
                        *okv = self.b.ins().band(*okv, small);
                    }
                    let len = Dv::V(len, u128::from(DYN_LAYOUT_LEN), 1);
                    count = self.dv_mul(okv, count, len)?;
                    *at += 24;
                }
                let el = match elem_desc {
                    Some(c) => match consts.get(*c)? {
                        yavs_ir::ConstData::Bytes(b) => {
                            fixed_layout(Ty::layout(types, consts, *elem, b).ok()?.0)
                        }
                        _ => return None,
                    },
                    None => self.dyn_layout(prog, *elem, p, at, okv)?,
                };
                if Ty::logic_leaf(types, ty).is_some() {
                    let n = self.dv_mul(okv, count, el.count)?;
                    // div_ceil(n, 64) * 32 cannot overflow.
                    let size = match n {
                        Dv::C(n) => Dv::C(n.div_ceil(64) * 32),
                        Dv::V(n, max, _) => {
                            let blocks = self.b.ins().ushr_imm_s(n, 6);
                            let rest = self.b.ins().band_imm_s(n, 63);
                            let part = self.b.ins().icmp_imm_s(IntCC::NotEqual, rest, 0);
                            let part = self.b.ins().uextend(I64, part);
                            let blocks = self.b.ins().iadd(blocks, part);
                            let size = self.b.ins().ishl_imm_s(blocks, 5);
                            Dv::V(size, (max / 64 + 1) * 32, 32)
                        }
                    };
                    return Some(DynLayout {
                        size,
                        align: 8,
                        count: n,
                        words: vec![size, Dv::C(8), Dv::C(0), n],
                    });
                }
                // A scalar element has its element size (`Ty::elem_size`).
                let (esize, align) = match types.get(*elem).and_then(Ty::elem_size) {
                    Some(n) => (Dv::C(n), n),
                    None => (el.size, el.align),
                };
                let stride = self.dv_round(okv, esize, align)?;
                let size = self.dv_mul(okv, stride, count)?;
                Some(DynLayout {
                    size,
                    align,
                    count,
                    words: vec![size, Dv::C(align), stride, count],
                })
            }
            Ty::Record { fields } => {
                let (mut off, mut align) = (Dv::C(0), 1u64);
                let mut words = vec![Dv::C(0), Dv::C(0)];
                for f in fields {
                    let fl = match f.desc {
                        Some(c) => match consts.get(c)? {
                            yavs_ir::ConstData::Bytes(b) => {
                                fixed_layout(Ty::layout(types, consts, f.ty, b).ok()?.0)
                            }
                            _ => return None,
                        },
                        None => self.dyn_layout(prog, f.ty, p, at, okv)?,
                    };
                    off = self.dv_round(okv, off, fl.align)?;
                    words.push(off);
                    off = self.dv_add(okv, off, fl.size)?;
                    align = align.max(fl.align);
                }
                let size = self.dv_round(okv, off, align)?;
                (words[0], words[1]) = (size, Dv::C(align));
                Some(DynLayout {
                    size,
                    align,
                    count: Dv::C(1),
                    words,
                })
            }
            _ => None,
        }
    }

    /// `Inst::LayoutOf` of `ty` from the run-time descriptor in `desc` (`dsz` bytes, `n` words) on a
    /// native frame: the words from the interpreter's layout memo in temporary memory
    /// (`yavs_rt_layout_into`), as `Machine::layout_of` makes them; the step it had before where
    /// that declines.
    fn layout_into(
        &mut self,
        pc: u32,
        i: &Inst,
        f: &Func,
        (ty, dst, desc): (yavs_ir::TyId, Reg, Reg),
        dsz: u32,
        n: u32,
    ) {
        let (slow, join) = self.slow_path_x(pc, i, f);
        note_site(2);
        let d = self.ld(desc);
        let pd = self.host(d, Some(desc), Op::C(0), Op::C(u64::from(dsz)), false, slow);
        let (tyv, dszv, nv) = (
            self.c32(ty.0),
            self.c64(i64::from(dsz)),
            self.c64(i64::from(n)),
        );
        let c = self.b.ins().call(
            self.imp.layout_into,
            &[self.env, self.mem, tyv, pd, dszv, nv],
        );
        let a = self.b.inst_results(c)[0];
        self.clear();
        let ok = self.b.ins().icmp_imm_s(IntCC::NotEqual, a, 0);
        self.guard(ok, slow);
        self.st(dst, a);
        self.join(join);
    }

    /// `Inst::Free`: the access value read from its cell here, the object deallocated by the host
    /// (`yavs_rt_free`), the cell set to null here; nothing for a null value. Where the host
    /// declines (a collection due, an error to report) the instruction is the interpreter's: a
    /// native frame leaves to it, frame mode steps it, as each did before.
    fn free(&mut self, pc: u32, i: &Inst, ptr: Reg) {
        let (slow, join) = self.slow_path(pc, i);
        let a = self.ld(ptr);
        let p = self.host(a, Some(ptr), Op::C(0), Op::C(8), true, slow);
        let h = self.b.ins().load(I64, self.gf, p, 0);
        let (call, null) = (self.b.create_block(), self.b.create_block());
        let nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, h, 0);
        self.brif_split(nz, call, null);
        self.b.switch_to_block(call);
        let c = self
            .b
            .ins()
            .call(self.imp.free, &[self.env, self.mem, h, p]);
        let st = self.b.inst_results(c)[0];
        self.clear();
        let ok = self.b.ins().icmp_imm_s(IntCC::NotEqual, st, 0);
        self.guard(ok, slow);
        let zero = self.b.ins().iconst(I64, 0);
        self.b.ins().store(self.gf, zero, p, 0);
        self.b.ins().jump(null, &[]);
        self.b.switch_to_block(null);
        self.join(join);
    }

    /// `Inst::New` (no descriptor) and `Inst::NewFill`: the descriptor and the data found here, the
    /// object made by the host (`yavs_rt_new`). Where the host declines (a collection or recycling
    /// due, an error to report) the instruction is stepped as before: in a native frame on a frame
    /// of the host's (`slow_path_x`), which leaves the frame when a collection is due.
    #[allow(clippy::too_many_arguments)]
    fn new_obj(
        &mut self,
        pc: u32,
        i: &Inst,
        f: &Func,
        dst: Reg,
        ty: yavs_ir::TyId,
        desc: Option<(Reg, u32)>,
        data: Reg,
        size: Reg,
        fill: u32,
        shared: bool,
    ) {
        let (slow, join) = self.slow_path_x(pc, i, f);
        let sz = self.ld(size);
        // The step's errors (an object of 4 GiB or more, a size that is not a multiple of the
        // fill) are the interpreter's.
        let big = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, sz, 1 << 32);
        self.guard(big, slow);
        if fill > 1 {
            let r = self.b.ins().urem_imm_u(sz, i64::from(fill));
            let z = self.b.ins().icmp_imm_s(IntCC::Equal, r, 0);
            self.guard(z, slow);
        }
        let (dp, dsize) = match desc {
            Some((d, n)) if n > 0 => {
                let dv = self.ld(d);
                (
                    self.host(dv, Some(d), Op::C(0), Op::C(u64::from(n)), false, slow),
                    n,
                )
            }
            _ => (self.c64(0), 0),
        };
        let n = if fill == 0 {
            Op::V(sz)
        } else {
            Op::C(u64::from(fill))
        };
        let av = self.ld(data);
        let sp = self.host(av, Some(data), Op::C(0), n, false, slow);
        let meta = self.c64(i64::from(ty.0) | i64::from(shared) << 32);
        let df = self.c64(i64::from(dsize) | i64::from(fill) << 32);
        let c = self
            .b
            .ins()
            .call(self.imp.new, &[self.env, self.mem, meta, dp, df, sp, sz]);
        let h = self.b.inst_results(c)[0];
        self.clear();
        let ok = self.b.ins().icmp_imm_s(IntCC::NotEqual, h, 0);
        self.guard(ok, slow);
        self.st(dst, h);
        self.join(join);
    }

    /// At the head of an element loop of a variant: the iterations but the last in the helper;
    /// what it leaves (a fault, an overlap, memory it does not reach, nothing to gain) is the
    /// generic code after this, which also runs the last iteration.
    fn eloop(&mut self, l: &yavs_interp::ElemLoop) -> Result<(), String> {
        if let Some(inv) = yavs_rt::eloop::invariant_steps(&l.prog, l.inputs.len())
            && crate::cache::eloop_helper().is_none()
        {
            self.eloop_plan(l, &inv);
            return Ok(());
        }
        let (ind, bound, step) = (self.ld(l.ind), self.ld(l.bound), self.ld(l.step));
        let (call, set, generic) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        // At least two iterations to go.
        let next = self.b.ins().iadd(ind, step);
        let a = self.b.ins().icmp(IntCC::NotEqual, ind, bound);
        let b = self.b.ins().icmp(IntCC::NotEqual, next, bound);
        let more = self.b.ins().band(a, b);
        self.brif_split(more, call, generic);
        self.b.switch_to_block(call);
        let ss = self.b.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            8 * yavs_interp::eloop::MAX_INPUTS as u32,
            3,
        ));
        let inputs = self.b.ins().stack_addr(I64, ss, 0);
        for (k, r) in l.inputs.iter().enumerate() {
            let v = self.ld(*r);
            self.b
                .ins()
                .store(MemFlagsData::trusted(), v, inputs, k as i32 * 8);
        }
        let t: Vec<u8> = l.prog.iter().flat_map(|w| w.to_le_bytes()).collect();
        let gv = *ok(self.imp.tables.get(&t), "element loop without data")?;
        let prog = self.b.ins().symbol_value(I64, gv);
        let n = self.nat.as_ref().expect("variant");
        let (depth, slots) = (n.depth, n.slots);
        let fhi = self.b.ins().ushr_imm_s(self.frame_hi.expect("variant"), 32);
        let nprog = self.c64(l.prog.len() as i64);
        let flen = self.c64(self.frame_len as i64);
        let c = self.b.ins().call(
            self.imp.eloop,
            &[
                self.env, self.mem, prog, nprog, inputs, ind, bound, step, depth, fhi, slots, flen,
            ],
        );
        let done = self.b.inst_results(c)[0];
        self.brif_split(done, set, generic);
        self.b.switch_to_block(set);
        let moved = self.b.ins().imul(done, step);
        let v = self.b.ins().iadd(ind, moved);
        self.st(l.ind, v);
        self.b.ins().jump(generic, &[]);
        self.b.switch_to_block(generic);
        self.clear();
        Ok(())
    }

    /// The iterations of an element loop but the last, planned and done in the code itself
    /// (#757): the steps of `yavs_interp::elem_loops` as straight-line code at the loop's head,
    /// each value at the first and the last iteration and its change per iteration, with the
    /// checks of `yavs_rt::eloop::run`. A failed check or memory the objects do not hold goes to the
    /// generic code, nothing written.
    fn eloop_plan(&mut self, l: &yavs_interp::ElemLoop, inv: &[bool]) {
        use yavs_interp::eloop::{ADD, ADDR, GET, IND, KONST, LD, LEN, MOV, MUL, POS, SET, SUB};
        let generic = self.b.create_block();
        let (ind, bound, step) = (self.ld(l.ind), self.ld(l.bound), self.ld(l.step));
        let (d0, o1) = self.b.ins().ssub_overflow(bound, ind);
        let (dist, o2) = self.b.ins().smul_overflow(d0, step);
        let lim = self.c64(ELOOP_LIMIT);
        let less = self.b.ins().icmp(IntCC::SignedLessThan, dist, lim);
        let m = self.b.ins().select(less, dist, lim);
        let up = self.b.ins().icmp_imm_s(IntCC::Equal, step, 1);
        let down = self.b.ins().icmp_imm_s(IntCC::Equal, step, -1);
        let unit = self.b.ins().bor(up, down);
        let two = self
            .b
            .ins()
            .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, m, 2);
        let noof = self.b.ins().bor(o1, o2);
        let noof = self.b.ins().icmp_imm_s(IntCC::Equal, noof, 0);
        let okc = self.b.ins().band(unit, two);
        let okc = self.b.ins().band(okc, noof);
        self.guard(okc, generic);
        let last = self.b.ins().iadd_imm_s(m, -1);
        // `step` is 1 or -1 and `m` at most `ELOOP_LIMIT`: no overflow, the distance was checked.
        let moved = self.b.ins().imul(step, last);
        let ind_last = self.b.ins().iadd(ind, moved);
        let c0 = self.c64(0);
        let mut val: Vec<EloopVal> = Vec::new();
        // Host address and bytes of what the plan read besides the vectors.
        let mut reads: Vec<(Value, u64)> = Vec::new();
        let mut gets: Option<(Option<Reg>, Value, EloopVal)> = None;
        let input = |v: i64| (v <= -2).then(|| l.inputs[(-2 - v) as usize]);
        let val_inv = |v: i64, inv: &[bool]| if v >= 0 { inv[v as usize] } else { v != IND };
        for (j, st) in l.prog.as_chunks::<4>().0.iter().enumerate() {
            let (a, bb, cc) = (st[1], st[2], st[3]);
            let get = |g: &mut Self, v: i64, val: &[EloopVal]| {
                if v >= 0 {
                    val[v as usize]
                } else if v == IND {
                    EloopVal {
                        first: ind,
                        change: step,
                        last: ind_last,
                        most: Some(1),
                    }
                } else {
                    let x = g.ld(l.inputs[(-2 - v) as usize]);
                    EloopVal::fixed(x, c0)
                }
            };
            let r = match st[0] {
                MOV => get(self, a, &val),
                KONST => EloopVal::fixed(self.c64(a), c0),
                ADD | SUB => {
                    let (x, y) = (get(self, a, &val), get(self, bb, &val));
                    let add = st[0] == ADD;
                    let (first, o) = self.ovf2(add, x.first, y.first);
                    if inv[j] {
                        self.ok_if(o, generic);
                        EloopVal::fixed(first, c0)
                    } else {
                        let (last, o2) = self.ovf2(add, x.last, y.last);
                        let mut bad = self.b.ins().bor(o, o2);
                        let most = x.most.zip(y.most).map(|(p, q)| p + q);
                        let change = if most.is_some() {
                            if add {
                                self.b.ins().iadd(x.change, y.change)
                            } else {
                                self.b.ins().isub(x.change, y.change)
                            }
                        } else {
                            let (c, o) = self.ovf2(add, x.change, y.change);
                            bad = self.b.ins().bor(bad, o);
                            c
                        };
                        self.ok_if(bad, generic);
                        EloopVal {
                            first,
                            change,
                            last,
                            most,
                        }
                    }
                }
                MUL => {
                    // One of them does not change (`invariant_steps`).
                    let (x, y) = (get(self, a, &val), get(self, bb, &val));
                    let (k, v) = if val_inv(a, inv) {
                        (x.first, y)
                    } else {
                        (y.first, x)
                    };
                    let (first, o) = self.b.ins().smul_overflow(k, v.first);
                    if inv[j] {
                        self.ok_if(o, generic);
                        EloopVal::fixed(first, c0)
                    } else {
                        let (last, o2) = self.b.ins().smul_overflow(k, v.last);
                        let (change, o3) = self.b.ins().smul_overflow(k, v.change);
                        let bad = self.b.ins().bor(o, o2);
                        let bad = self.b.ins().bor(bad, o3);
                        self.ok_if(bad, generic);
                        EloopVal {
                            first,
                            change,
                            last,
                            most: None,
                        }
                    }
                }
                POS | LEN => {
                    let d = get(self, a, &val).first;
                    let p = self.host(
                        d,
                        input(a),
                        Op::C(bb as u64 * 24),
                        Op::C(24),
                        false,
                        generic,
                    );
                    reads.push((p, 24));
                    let (dl, dr, dir) = self.dope_words(p);
                    if st[0] == LEN {
                        let (n, fits) = self.len_of(dl, dr, dir);
                        let big = self
                            .b
                            .ins()
                            .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, n, 0);
                        let okc = self.b.ins().band(fits, big);
                        self.guard(okc, generic);
                        EloopVal::fixed(n, c0)
                    } else {
                        let x = get(self, cc, &val);
                        let dn = self.b.ins().icmp_imm_s(IntCC::Equal, dir, 1);
                        let u = self.b.ins().icmp_imm_s(IntCC::Equal, dir, 0);
                        let known = self.b.ins().bor(u, dn);
                        self.guard(known, generic);
                        let lo = self.b.ins().select(dn, dr, dl);
                        let hi = self.b.ins().select(dn, dl, dr);
                        let ge = self.b.ins().icmp(IntCC::SignedLessThanOrEqual, lo, x.first);
                        let le = self.b.ins().icmp(IntCC::SignedLessThanOrEqual, x.first, hi);
                        let ge1 = self.b.ins().icmp(IntCC::SignedLessThanOrEqual, lo, x.last);
                        let le1 = self.b.ins().icmp(IntCC::SignedLessThanOrEqual, x.last, hi);
                        let inside = self.b.ins().band(ge, le);
                        let inside1 = self.b.ins().band(ge1, le1);
                        let inside = self.b.ins().band(inside, inside1);
                        self.guard(inside, generic);
                        // Both ends lie between the bounds: the positions lie between 0 and
                        // their distance, which the first one tests.
                        let from = self.b.ins().select(dn, dl, x.first);
                        let to = self.b.ins().select(dn, x.first, dl);
                        let (p0, o) = self.b.ins().ssub_overflow(from, to);
                        let froml = self.b.ins().select(dn, dl, x.last);
                        let tol = self.b.ins().select(dn, x.last, dl);
                        let (p1, o2) = self.b.ins().ssub_overflow(froml, tol);
                        let mut bad = self.b.ins().bor(o, o2);
                        let change = if x.most.is_some() {
                            let neg = self.b.ins().ineg(x.change);
                            self.b.ins().select(dn, neg, x.change)
                        } else {
                            let (neg, o) = self.b.ins().ssub_overflow(c0, x.change);
                            let o = self.b.ins().band(o, dn);
                            bad = self.b.ins().bor(bad, o);
                            self.b.ins().select(dn, neg, x.change)
                        };
                        self.ok_if(bad, generic);
                        EloopVal {
                            first: p0,
                            change,
                            last: p1,
                            most: x.most,
                        }
                    }
                }
                LD => {
                    let base = get(self, a, &val).first;
                    let p = self.host(
                        base,
                        input(a),
                        Op::C(bb as u64),
                        Op::C(cc as u64),
                        false,
                        generic,
                    );
                    reads.push((p, cc as u64));
                    let nf = self.gf;
                    let w = match cc {
                        1 => self.b.ins().uload8(I64, nf, p, 0),
                        4 => self.b.ins().uload32(nf, p, 0),
                        _ => self.b.ins().load(I64, nf, p, 0),
                    };
                    EloopVal::fixed(w, c0)
                }
                ADDR => {
                    let base = get(self, a, &val).first;
                    let lo = self.lo32(base);
                    let lo = self.b.ins().iadd_imm_s(lo, bb);
                    let fits =
                        self.b
                            .ins()
                            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, lo, 0xffff_ffff);
                    self.guard(fits, generic);
                    let hi = self.b.ins().ushr_imm_s(base, 32);
                    let hi = self.b.ins().ishl_imm_s(hi, 32);
                    EloopVal::fixed(self.b.ins().bor(hi, lo), c0)
                }
                GET => {
                    let base = get(self, a, &val).first;
                    let x = get(self, bb, &val);
                    gets = Some((input(a), base, x));
                    EloopVal::fixed(c0, c0)
                }
                SET => {
                    let base = get(self, a, &val).first;
                    let x = get(self, bb, &val);
                    let (dp, dlo, dhi) = self.eloop_stream(input(a), base, x, true, generic);
                    // Nothing it read is among the elements it writes.
                    for &(rs, n) in &reads {
                        let re = self.b.ins().iadd_imm_s(rs, n as i64);
                        let below = self.b.ins().icmp(IntCC::UnsignedLessThan, rs, dhi);
                        let above = self.b.ins().icmp(IntCC::UnsignedLessThan, dlo, re);
                        let hit = self.b.ins().band(below, above);
                        let apart = self.b.ins().icmp_imm_s(IntCC::Equal, hit, 0);
                        self.guard(apart, generic);
                    }
                    let (sp, s_e0, s_step, code) = if cc >= 0 {
                        let (sr, sb, sx) = gets.expect("`invariant_steps` has a GET");
                        let (sp, _, _) = self.eloop_stream(sr, sb, sx, false, generic);
                        (sp, sx.first, sx.change, c0)
                    } else {
                        let code = get(self, cc, &val).first;
                        let okc = self
                            .b
                            .ins()
                            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, code, 8);
                        self.guard(okc, generic);
                        (c0, c0, c0, code)
                    };
                    let next = self.b.create_block();
                    let done = self.b.append_block_param(next, I64);
                    if cc >= 0 {
                        let sx = gets.expect("`invariant_steps` has a GET").2;
                        self.eloop_short(sp, sx, dp, x, m, last, next);
                    }
                    let c = self.b.ins().call(
                        self.imp.eloop_exec,
                        &[sp, s_e0, s_step, dp, x.first, x.change, code, m],
                    );
                    let r = self.b.inst_results(c)[0];
                    self.b.ins().jump(next, &[BlockArg::Value(r)]);
                    self.b.switch_to_block(next);
                    let moved = self.b.ins().imul(done, step);
                    let v = self.b.ins().iadd(ind, moved);
                    self.st(l.ind, v);
                    self.b.ins().jump(generic, &[]);
                    self.b.switch_to_block(generic);
                    self.clear();
                    return;
                }
                _ => unreachable!("`invariant_steps` knows the operations"),
            };
            val.push(r);
        }
        unreachable!("`invariant_steps`: the program ends with a SET");
    }

    /// `x + y` or `x - y` and its overflow flag.
    fn ovf2(&mut self, add: bool, x: Value, y: Value) -> (Value, Value) {
        if add {
            self.b.ins().sadd_overflow(x, y)
        } else {
            self.b.ins().ssub_overflow(x, y)
        }
    }

    /// On to `slow` when the flag `bad` is set.
    fn ok_if(&mut self, bad: Value, slow: Block) {
        let okc = self.b.ins().icmp_imm_s(IntCC::Equal, bad, 0);
        self.guard(okc, slow);
    }

    /// The elements `x` of the vector at `base`, all in its object: the host pointer to its first
    /// byte and the byte range of the blocks they touch.
    fn eloop_stream(
        &mut self,
        reg: Option<Reg>,
        base: Value,
        x: EloopVal,
        write: bool,
        slow: Block,
    ) -> (Value, Value, Value) {
        let a = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, x.first, 1 << 32);
        let b = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, x.last, 1 << 32);
        let inside = self.b.ins().band(a, b);
        self.guard(inside, slow);
        let lower = self.b.ins().icmp(IntCC::UnsignedLessThan, x.first, x.last);
        let lo = self.b.ins().select(lower, x.first, x.last);
        let hi = self.b.ins().select(lower, x.last, x.first);
        let blo = self.b.ins().ushr_imm_s(lo, 6);
        let blo = self.b.ins().ishl_imm_s(blo, 5);
        let bhi = self.b.ins().ushr_imm_s(hi, 6);
        let bhi = self.b.ins().ishl_imm_s(bhi, 5);
        let end = self.b.ins().iadd_imm_s(bhi, 32);
        let p = self.host(base, reg, Op::C(0), Op::V(end), write, slow);
        let from = self.b.ins().iadd(p, blo);
        let to = self.b.ins().iadd(p, end);
        (p, from, to)
    }

    /// A copy within one plane block each side, the same direction, the blocks apart: the plane
    /// copy of `yavs_rt::eloop::exec` inline, on to `done` with `m`; anything else goes on in
    /// a new block.
    #[allow(clippy::too_many_arguments)]
    fn eloop_short(
        &mut self,
        sp: Value,
        s: EloopVal,
        dp: Value,
        d: EloopVal,
        m: Value,
        last: Value,
        done: Block,
    ) {
        let low = |g: &mut Self, x: EloopVal| {
            let less = g.b.ins().icmp(IntCC::UnsignedLessThan, x.last, x.first);
            g.b.ins().select(less, x.last, x.first)
        };
        let (ls, ld) = (low(self, s), low(self, d));
        let (os, od) = (
            self.b.ins().band_imm_s(ls, 63),
            self.b.ins().band_imm_s(ld, 63),
        );
        let blk = |g: &mut Self, p: Value, e: Value| {
            let k = g.b.ins().ushr_imm_s(e, 6);
            let k = g.b.ins().ishl_imm_s(k, 5);
            g.b.ins().iadd(p, k)
        };
        let (ps, pd) = (blk(self, sp, ls), blk(self, dp, ld));
        let same = self.b.ins().icmp(IntCC::Equal, s.change, d.change);
        let up = self.b.ins().icmp_imm_s(IntCC::Equal, s.change, 1);
        let down = self.b.ins().icmp_imm_s(IntCC::Equal, s.change, -1);
        let unit = self.b.ins().bor(up, down);
        let se = self.b.ins().iadd(os, m);
        let de = self.b.ins().iadd(od, m);
        let fs = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, se, 64);
        let fd = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, de, 64);
        // The blocks' bytes apart, as `exec` compares them.
        let es = self.b.ins().iadd_imm_s(ps, 32);
        let ed = self.b.ins().iadd_imm_s(pd, 32);
        let sb = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, es, pd);
        let db = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, ed, ps);
        let apart = self.b.ins().bor(sb, db);
        let okc = self.b.ins().band(same, unit);
        let okc = self.b.ins().band(okc, fs);
        let okc = self.b.ins().band(okc, fd);
        let okc = self.b.ins().band(okc, apart);
        let (inl, call) = (self.b.create_block(), self.b.create_block());
        self.brif_split(okc, inl, call);
        self.b.switch_to_block(inl);
        // `m` is 2 to 64: `(2 << (m - 1)) - 1` is its mask.
        let two = self.c64(2);
        let mask = self.b.ins().ishl(two, last);
        let mask = self.b.ins().iadd_imm_s(mask, -1);
        let hole = self.b.ins().ishl(mask, od);
        let hole = self.b.ins().bnot(hole);
        let nf = self.gf;
        for k in 0..4 {
            let w = self.b.ins().load(I64, nf, ps, k * 8);
            let w = self.b.ins().ushr(w, os);
            let w = self.b.ins().band(w, mask);
            let w = self.b.ins().ishl(w, od);
            let keep = self.b.ins().load(I64, nf, pd, k * 8);
            let keep = self.b.ins().band(keep, hole);
            let v = self.b.ins().bor(keep, w);
            self.b.ins().store(nf, v, pd, k * 8);
        }
        self.b.ins().jump(done, &[BlockArg::Value(m)]);
        self.b.switch_to_block(call);
    }

    /// A search loop at its head: the iterations that need nothing special run in
    /// `yavs_rt_scan`, which leaves the index and element in their registers and names the exit
    /// (1 `found`, 2 `end`); what it leaves (a fault, a long loop, memory it does not reach) is the
    /// generic code after.
    fn scan(&mut self, l: &yavs_interp::SearchLoop, found: Block, end: Block) {
        let ss =
            self.b
                .create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 32, 3));
        let out = self.b.ins().stack_addr(I64, ss, 0);
        let depth = self.nat.as_ref().expect("variant").depth;
        let args = [
            self.env,
            self.mem,
            self.c64(scan_ctl(l) as i64),
            self.ld(l.dope),
            self.ld(l.base),
            self.ld(l.idx),
            self.ld(l.x),
            self.ld(l.e),
            self.c64(l.shape.delta),
            out,
            depth,
        ];
        let c = self.b.ins().call(self.imp.scan, &args);
        let iters = self.b.inst_results(c)[0];
        let (done, generic, not_found) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.brif_split(iters, done, generic);
        self.b.switch_to_block(done);
        let t = MemFlagsData::trusted();
        let (i, ch, hit) = (
            self.b.ins().load(I64, t, out, 0),
            self.b.ins().load(I64, t, out, 8),
            self.b.ins().load(I64, t, out, 16),
        );
        self.st(l.idx, i);
        self.st(l.ch, ch);
        let is1 = self.b.ins().icmp_imm_s(IntCC::Equal, hit, 1);
        self.b.ins().brif(is1, found, &[], not_found, &[]);
        self.b.switch_to_block(not_found);
        let is2 = self.b.ins().icmp_imm_s(IntCC::Equal, hit, 2);
        self.b.ins().brif(is2, end, &[], generic, &[]);
        self.b.switch_to_block(generic);
        self.clear();
    }

    /// The poll at a retreating `Br` of a process that never suspends: leave at `pc` before
    /// counting (the interpreter's step counts this jump) at a stop request or when the count
    /// reaches a multiple of `SPIN_CHECK`.
    fn spin_poll(&mut self, pc: u32) {
        let v = self.spin.expect("spin variable");
        let flags = self.mem_ld(MEM_STOP);
        let byte = self.b.ins().atomic_load(I8, MemFlagsData::trusted(), flags);
        let hit = self
            .b
            .ins()
            .band_imm_s(byte, i64::from(yavs_interp::STOP_BIT));
        let stop = self.b.ins().icmp_imm_s(IntCC::NotEqual, hit, 0);
        let n = self.b.use_var(v);
        let n = self.b.ins().iadd_imm_s(n, 1);
        let low = self
            .b
            .ins()
            .band_imm_s(n, yavs_interp::SPIN_CHECK as i64 - 1);
        let check = self.b.ins().icmp_imm_s(IntCC::Equal, low, 0);
        let bad = self.b.ins().bor(stop, check);
        self.exit_if(bad, pc);
        self.b.def_var(v, n);
    }

    /// Whether register `r` is a constant the interpreter preloads (`fixed_consts`).
    fn fk_int(&self, r: usize) -> bool {
        self.fixed.get(r).copied().flatten().is_some()
    }

    /// Leave to the interpreter at `pc` when `bad` holds; code goes on after it.
    fn exit_if(&mut self, bad: Value, pc: u32) {
        let out = self.b.create_block();
        let cont = self.b.create_block();
        self.b.set_cold_block(out);
        self.brif_split(bad, out, cont);
        self.b.switch_to_block(out);
        self.leave_at(pc);
        self.b.switch_to_block(cont);
    }

    /// The real in `src` rounded to an integer as `arith::real_to_int` does (half away from
    /// zero); one that does not fit an `i64` (or a NaN) leaves at `pc` for the interpreter's error.
    fn f_to_i(&mut self, src: Reg, pc: u32) -> Value {
        note_site(3);
        let x = self.ldf(src);
        // `x - trunc(x)` is exact, so a fraction of at least one half rounds away.
        let t = self.b.ins().trunc(x);
        let d = self.b.ins().fsub(x, t);
        let d = self.b.ins().fabs(d);
        let half = self.b.ins().f64const(0.5);
        let away = self.b.ins().fcmp(FloatCC::GreaterThanOrEqual, d, half);
        let one = self.b.ins().f64const(1.0);
        let one = self.b.ins().fcopysign(one, x);
        let up = self.b.ins().fadd(t, one);
        let r = self.b.ins().select(away, up, t);
        let (lo, hi) = (
            self.b.ins().f64const(-9_223_372_036_854_775_808.0),
            self.b.ins().f64const(9_223_372_036_854_775_808.0),
        );
        let a = self.b.ins().fcmp(FloatCC::UnorderedOrLessThan, r, lo);
        let b = self
            .b
            .ins()
            .fcmp(FloatCC::UnorderedOrGreaterThanOrEqual, r, hi);
        let bad = self.b.ins().bor(a, b);
        self.exit_if(bad, pc);
        self.b.ins().fcvt_to_sint_sat(I64, r)
    }

    fn range_exit(&mut self, x: Value, lo: Value, hi: Value, pc: u32) {
        // Constant bounds of a range that is not empty: one unsigned compare of `x - lo`.
        if let (Some(l), Some(h)) = (self.const_of(lo), self.const_of(hi))
            && l <= h
        {
            let rel = self.b.ins().iadd_imm_s(x, l.wrapping_neg());
            let bad = self.b.ins().icmp_imm_s(
                IntCC::UnsignedGreaterThan,
                rel,
                (h as u64).wrapping_sub(l as u64) as i64,
            );
            self.exit_if(bad, pc);
            return;
        }
        let a = self.b.ins().icmp(IntCC::SignedLessThan, x, lo);
        let b = self.b.ins().icmp(IntCC::SignedGreaterThan, x, hi);
        let bad = self.b.ins().bor(a, b);
        self.exit_if(bad, pc);
    }

    /// Update `iv` for what `i` proves and defines.
    fn iv_track(&mut self, f: &Func, i: &Inst) {
        // As the optimiser's analysis: an interval says nothing beyond a suspension.
        let suspends = match *i {
            Inst::Suspend { .. } => true,
            Inst::Call { func, .. } | Inst::CallProt { func, .. } => self
                .prog
                .func(func)
                .is_none_or(|g| g.flags.contains(yavs_ir::FuncFlags::MAY_SUSPEND)),
            _ => false,
        };
        if suspends {
            self.iv.fill(None);
        }
        let out = yavs_ir::opt::iv_after(i, |r| self.iv_of(r));
        for d in yavs_interp::inst_regs(f, i).1 {
            if let Some(x) = self.iv.get_mut(d.0 as usize) {
                *x = None;
            }
        }
        if let Some((r, v)) = out.or(self.iv_next.take())
            && let Some(x) = self.iv.get_mut(r.0 as usize)
        {
            *x = Some(v);
        }
        self.iv_next = None;
    }

    /// The interval of register `r` at the current instruction.
    fn iv_of(&self, r: Reg) -> yavs_ir::opt::Iv {
        if let Some(Some(c)) = self.fixed.get(r.0 as usize) {
            return (*c, *c);
        }
        self.iv
            .get(r.0 as usize)
            .copied()
            .flatten()
            .unwrap_or(yavs_ir::opt::IV_FULL)
    }

    /// Whether `a op b` is proved to stay within `i64`.
    fn no_overflow(&self, op: IntOp, a: Reg, b: Reg) -> bool {
        !no_proofs() && yavs_ir::opt::no_overflow(op, self.iv_of(a), self.iv_of(b))
    }

    /// `x op y` for an operation `no_overflow` proved (`Add`, `Sub`, `Mul`): no test.
    fn int_op_exact(&mut self, op: IntOp, x: Value, y: Value) -> Value {
        match op {
            IntOp::Add => self.b.ins().iadd(x, y),
            IntOp::Sub => self.b.ins().isub(x, y),
            _ => self.b.ins().imul(x, y),
        }
    }

    /// `x op y` as `yavs_std::arith`, leaving at `pc` wherever it reports an error. `None` for
    /// `**`, which goes through the interpreter.
    fn int_op(&mut self, op: IntOp, x: Value, y: Value, pc: u32) -> Option<Value> {
        self.int_op_in(op, x, y, pc, None)
    }

    /// `int_op` whose result is then checked against the constant `bounds`. An addition of a
    /// constant tests the sum against the operand (`add`, `cmp`, `jcc` instead of `seto`, `test`,
    /// `jne`), and not at all when every wrapped sum is outside the bounds.
    fn int_op_in(
        &mut self,
        op: IntOp,
        x: Value,
        y: Value,
        pc: u32,
        bounds: Option<(i64, i64)>,
    ) -> Option<Value> {
        let addend = match op {
            IntOp::Add => self
                .const_of(y)
                .map(|c| (x, c))
                .or_else(|| self.const_of(x).map(|c| (y, c))),
            IntOp::Sub => self
                .const_of(y)
                .and_then(|c| c.checked_neg())
                .map(|c| (x, c)),
            _ => None,
        };
        if let Some((x, d)) = addend {
            let v = self.b.ins().iadd_imm_s(x, d);
            // A sum that wrapped is below `MIN + d` (d > 0) or above `MAX + d` (d < 0).
            let caught = bounds.is_some_and(|(l, h)| {
                l <= h
                    && (d >= 0 && l >= i64::MIN.wrapping_add(d)
                        || d < 0 && h <= i64::MAX.wrapping_add(d))
            });
            if d != 0 && !caught {
                let cc = if d > 0 {
                    IntCC::SignedLessThan
                } else {
                    IntCC::SignedGreaterThan
                };
                let bad = self.b.ins().icmp(cc, v, x);
                self.exit_if(bad, pc);
            }
            return Some(v);
        }
        Some(match op {
            IntOp::Add => {
                let (v, o) = self.b.ins().sadd_overflow(x, y);
                self.exit_if(o, pc);
                v
            }
            IntOp::Sub => {
                let (v, o) = self.b.ins().ssub_overflow(x, y);
                self.exit_if(o, pc);
                v
            }
            IntOp::Mul => {
                let (v, o) = self.b.ins().smul_overflow(x, y);
                self.exit_if(o, pc);
                v
            }
            IntOp::Div | IntOp::Rem | IntOp::Mod => {
                let zero = self.b.ins().icmp_imm_s(IntCC::Equal, y, 0);
                let m1 = self.b.ins().icmp_imm_s(IntCC::Equal, y, -1);
                if op == IntOp::Div {
                    let min = self.b.ins().icmp_imm_s(IntCC::Equal, x, i64::MIN);
                    let o = self.b.ins().band(min, m1);
                    let bad = self.b.ins().bor(zero, o);
                    self.exit_if(bad, pc);
                    return Some(self.b.ins().sdiv(x, y));
                }
                self.exit_if(zero, pc);
                // x rem -1 is 0; srem could trap on MIN rem -1.
                let one = self.c64(1);
                let ys = self.b.ins().select(m1, one, y);
                let r = self.b.ins().srem(x, ys);
                if op == IntOp::Rem {
                    return Some(r);
                }
                let nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, r, 0);
                let rn = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, r, 0);
                let yn = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, y, 0);
                let diff = self.b.ins().bxor(rn, yn);
                let fix = self.b.ins().band(nz, diff);
                let sum = self.b.ins().iadd(r, y);
                self.b.ins().select(fix, sum, r)
            }
            IntOp::Pow => self.arith(yavs_interp::ARITH_IPOW, x, y, pc),
        })
    }

    /// `yavs_rt_arith` of `op` (`yavs_interp::arith_of`) on `a` and `b`: the result, or the
    /// instruction at `pc` left to the interpreter where it fails.
    fn arith(&mut self, op: u64, a: Value, b: Value, pc: u32) -> Value {
        let ss =
            self.b
                .create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 8, 3));
        let out = self.b.ins().stack_addr(I64, ss, 0);
        let k = self.c64(op as i64);
        let c = self.b.ins().call(self.imp.arith, &[k, a, b, out]);
        let ok = self.b.inst_results(c)[0];
        let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
        self.exit_if(bad, pc);
        self.b.ins().load(I64, MemFlagsData::trusted(), out, 0)
    }

    /// Call a callback (the arguments after env, regs, mem) that returns `GO` or what the
    /// compiled function returns at once; code goes on when it returned `GO`.
    fn call_go(&mut self, f: FuncRef, rest: &[Value], cont_here: bool) {
        if self.nat.is_none() {
            self.spill(self.pc);
        }
        // The step, signal and wait callbacks never read the register array (LLVM's code passes
        // it for its alias analysis): a zero, not a reload of `regs` from the stack.
        let unused = [
            self.imp.step,
            self.imp.signal,
            self.imp.wait,
            self.imp.wait_same,
            self.imp.wait_at,
        ];
        let regs = if unused.contains(&f) || self.imp.steps == Some(f) {
            self.c64(0)
        } else {
            self.regs
        };
        // Every callback here takes the activation's `env` from the view when given none
        // (`rt::env_or`): frame-mode code is entered only through `rt::enter`, which sets it.
        let env = if self.nat.is_none() {
            self.c64(0)
        } else {
            self.env
        };
        let mut args = if f == self.imp.drive_f {
            vec![self.mem]
        } else {
            vec![env, regs, self.mem]
        };
        args.extend_from_slice(rest);
        let call = self.b.ins().call(f, &args);
        let r = self.b.inst_results(call)[0];
        self.clear();
        let cont = self.b.create_block();
        let go = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, r, i64::from(GO as i32));
        self.b
            .ins()
            .brif(go, cont, &[], self.exit, &[BlockArg::Value(r)]);
        self.b.switch_to_block(cont);
        let _ = cont_here;
    }

    /// Execute the instruction `i` at `pc` in the interpreter.
    fn step(&mut self, pc: u32, i: &Inst) {
        if self.nat.is_some() {
            self.bad = Some(format!("{i:?}"));
            return;
        }
        self.fill_result(pc);
        let d = format!("{i:?}");
        self.stepped
            .push(d.split([' ', '{', '(']).next().unwrap_or("").to_string());
        if via_signal(i) {
            let (p, e) = (self.c32(pc), self.c32(0));
            self.call_go(self.imp.signal, &[p, e], true);
            return;
        }
        let at = if keeps_objects(i) { pc | KEEP } else { pc };
        let pcv = self.c32(at);
        self.call_go(self.imp.step, &[pcv], true);
    }

    /// The signal instruction at `pc` through `yavs_rt_signal`.
    fn signal(&mut self, pc: u32, edge: u32) {
        if self.nat.is_some() {
            self.bad = Some("signal operation".into());
            return;
        }
        let (p, e) = (self.c32(pc), self.c32(edge));
        self.call_go(self.imp.signal, &[p, e], true);
    }

    /// A block that steps the instruction at `pc` in the interpreter and goes on at the
    /// returned join block (emitted after the body).
    fn slow_path(&mut self, pc: u32, i: &Inst) -> (Block, Block) {
        let (block, join) = (self.b.create_block(), self.b.create_block());
        if self.nat.is_none() {
            let rs = self.pend_live(pc);
            if !rs.is_empty() {
                self.snaps.insert(block, rs);
            }
        }
        self.slows.push(Slow {
            block,
            join,
            pc,
            keep: keeps_objects(i),
            edge: via_signal(i).then_some(0),
            read: None,
            endstmt: false,
            xstep: false,
        });
        (block, join)
    }

    /// `slow_path` for an instruction a native frame can have the interpreter execute on a frame
    /// of its own (`xstep_wide`): the code goes on after it instead of leaving.
    fn slow_path_x(&mut self, pc: u32, i: &Inst, f: &Func) -> (Block, Block) {
        let (block, join) = self.slow_path(pc, i);
        if self.nat.is_some()
            && xstep_wide(f, i)
            && let Some(sl) = self.slows.last_mut()
        {
            sl.xstep = true;
        }
        (block, join)
    }

    /// Go on in a new block when `okc`, else take `slow`.
    fn guard(&mut self, okc: Value, slow: Block) {
        let go = self.b.create_block();
        self.brif_split(okc, go, slow);
        self.b.switch_to_block(go);
    }

    /// The operands of `v` when it is the `band` (`and`) or `bor` of two truth values (compare
    /// results or such combinations of them).
    fn bool_pair(&self, v: Value, and: bool) -> Option<(Value, Value)> {
        let dfg = &self.b.func.dfg;
        let truth = |x: Value| match dfg.value_def(x) {
            ir::ValueDef::Result(i, 0) => {
                matches!(dfg.insts[i].opcode(), ir::Opcode::Icmp | ir::Opcode::Fcmp)
            }
            _ => false,
        };
        let ir::ValueDef::Result(i, 0) = dfg.value_def(v) else {
            return None;
        };
        let want = if and {
            ir::Opcode::Band
        } else {
            ir::Opcode::Bor
        };
        if dfg.insts[i].opcode() != want {
            return None;
        }
        let [a, b] = *dfg.inst_args(i) else {
            return None;
        };
        let ok = |x: Value| {
            truth(x) || self.bool_pair(x, true).is_some() || self.bool_pair(x, false).is_some()
        };
        (ok(a) && ok(b)).then_some((a, b))
    }

    /// `brif c, t, f` without arguments, a conjunction or disjunction of compares as one branch per
    /// compare (a compare and a conditional jump each, where the combined truth value is two
    /// `setcc`s, an `and` and a `test`).
    fn brif_split(&mut self, c: Value, t: Block, f: Block) {
        if let Some((a, b)) = self.bool_pair(c, true) {
            let mid = self.b.create_block();
            self.brif_split(a, mid, f);
            self.b.switch_to_block(mid);
            self.brif_split(b, t, f);
        } else if let Some((a, b)) = self.bool_pair(c, false) {
            let mid = self.b.create_block();
            self.brif_split(a, t, mid);
            self.b.switch_to_block(mid);
            self.brif_split(b, t, f);
        } else {
            self.b.ins().brif(c, t, &[], f, &[]);
        }
    }

    /// End the fast path at the slow path's join block.
    /// The definitions deferred on the fast path are block parameters of the join, which the slow
    /// path loads from the frame after the step.
    fn join(&mut self, join: Block) {
        let fresh = self.fresh.clone();
        self.join_with(join, &fresh);
    }

    /// `join`, with the values in hand of registers `rs` as block parameters of the join (frame
    /// mode: the slow path loads them from the frame after the step).
    fn join_with(&mut self, join: Block, rs: &[u32]) {
        let rs: Vec<u32> = rs
            .iter()
            .copied()
            .filter(|&r| self.nat.is_none() && self.cache[r as usize].is_some())
            .collect();
        let args: Vec<BlockArg> = rs
            .iter()
            .map(|&r| BlockArg::Value(self.cache[r as usize].expect("cached")))
            .collect();
        let ps: Vec<Value> = rs
            .iter()
            .map(|_| self.b.append_block_param(join, I64))
            .collect();
        self.b.ins().jump(join, &args);
        self.b.switch_to_block(join);
        let fresh = std::mem::take(&mut self.fresh);
        self.clear();
        self.fresh = fresh;
        for (&r, v) in rs.iter().zip(ps) {
            self.cache[r as usize] = Some(v);
        }
        if !rs.is_empty() {
            self.jparams.insert(join, rs);
        }
    }

    /// The host pointer for `n` bytes at address `a` plus `extra`: the frame's slots, the
    /// temporary area and (reading) the instance data inline as `Mem::find`, other memory
    /// through `yavs_rt_host`; takes `slow` when the access is the interpreter's.
    fn host(
        &mut self,
        a: Value,
        reg: Option<Reg>,
        extra: Op,
        n: Op,
        write: bool,
        slow: Block,
    ) -> Value {
        // A pointer loaded from a slot that holds a frame address (`slot_targets`): one compare of
        // the whole address, then the frame's own bytes; anything else takes the lookup below.
        if self.nat.is_none()
            && let Some(r) = reg
            && let Some(t) = self.fguess.get(r.0 as usize).copied().flatten()
        {
            let fh = self.mem_ld(MEM_FRAME);
            let hi = self.b.ins().ishl_imm_s(fh, 32);
            let want = self.b.ins().bor_imm_s(hi, t as i64);
            let is = self.b.ins().icmp(IntCC::Equal, a, want);
            let (hit, miss, done) = (
                self.b.create_block(),
                self.b.create_block(),
                self.b.create_block(),
            );
            let p = self.b.append_block_param(done, I64);
            self.brif_split(is, hit, miss);
            let (known, slots) = (self.known[r.0 as usize], self.slots);
            self.b.switch_to_block(hit);
            self.known[r.0 as usize] = Some(Known::Frame(t));
            self.fguess[r.0 as usize] = None;
            let ph = self.host(a, reg, extra, n, write, slow);
            self.b.ins().jump(done, &[BlockArg::Value(ph)]);
            // Neither branch's values dominate the join.
            (self.known[r.0 as usize], self.slots) = (known, slots);
            self.b.switch_to_block(miss);
            let pm = self.host(a, reg, extra, n, write, slow);
            self.b.ins().jump(done, &[BlockArg::Value(pm)]);
            (self.known[r.0 as usize], self.slots) = (known, slots);
            self.fguess[r.0 as usize] = Some(t);
            self.b.switch_to_block(done);
            return p;
        }
        // An address parameter of a native frame (or an `Index` of one): a test against the region
        // resolved at the entry, the ordinary lookup when it fails.
        // A held enclosing frame misses only where its region could not be resolved (the root
        // frame's slots elsewhere): its miss is the runtime's lookup, not the inline chain.
        let (held, up) = match reg.and_then(|r| self.known.get(r.0 as usize)) {
            // Package data always resolves: its miss is the runtime's lookup too.
            Some(Some(Known::Param(k))) => (Some(*k), self.pkgs.iter().any(|p| p.1 == *k)),
            Some(Some(Known::Up(d))) => {
                (self.ups.get(usize::from(*d) - 1).copied().flatten(), true)
            }
            _ => (None, false),
        };
        if self.nat.is_some()
            && let Some(k) = held
            && let Some(&h) = self.pres.get(usize::from(k))
            && (h.write || !write)
        {
            let (ev, nv) = (self.op(extra), self.op(n));
            let lo = self.lo32(a);
            let off = self.b.ins().iadd(lo, ev);
            let len = match h.val {
                Some((_, l)) => l,
                None => self.b.ins().stack_load(I64, I64, h.ss, 8),
            };
            let okc = self.in_range(off, nv, len);
            let (fast, miss, done) = (
                self.b.create_block(),
                self.b.create_block(),
                self.b.create_block(),
            );
            let p = self.b.append_block_param(done, I64);
            self.b.set_cold_block(miss);
            self.brif_split(okc, fast, miss);
            self.b.switch_to_block(fast);
            let ptr = match h.val {
                Some((p, _)) => p,
                None => self.b.ins().stack_load(I64, I64, h.ss, 0),
            };
            let pf = self.b.ins().iadd(ptr, off);
            if hold_check() {
                let (w, depth) = (
                    self.c32(u32::from(write)),
                    self.nat.as_ref().map(|n| n.depth).expect("nat"),
                );
                self.b.ins().call(
                    self.imp.hold_check,
                    &[self.env, self.mem, a, ev, nv, w, depth, pf],
                );
            }
            self.b.ins().jump(done, &[BlockArg::Value(pf)]);
            self.b.switch_to_block(miss);
            if up {
                let got = self.b.create_block();
                let pm = self.b.append_block_param(got, I64);
                self.host_call(a, ev, nv, write, got, slow);
                self.b.switch_to_block(got);
                self.nonnull(pm, nv, slow);
                self.b.ins().jump(done, &[BlockArg::Value(pm)]);
            } else {
                let pm = self.host(a, None, Op::V(ev), Op::V(nv), write, slow);
                self.b.ins().jump(done, &[BlockArg::Value(pm)]);
            }
            self.b.switch_to_block(done);
            return p;
        }
        if let Some(Some(Known::FrameObj(s, e))) = reg.and_then(|r| self.known.get(r.0 as usize)) {
            let (s, e) = (*s, *e);
            let (ev, nv) = (self.op(extra), self.op(n));
            let lo = self.lo32(a);
            let off = self.b.ins().iadd(lo, ev);
            // (The offset of the address counts from the object's start.)
            let len = self.c64(i64::from(e - s));
            let okc = self.in_range(off, nv, len);
            self.guard(okc, slow);
            let slots = self.slots();
            let base = self.b.ins().iadd_imm_s(slots, i64::from(s));
            return self.b.ins().iadd(base, off);
        }
        let frame = reg.and_then(|r| self.frame_of(r));
        let heap = reg.and_then(|r| match self.known.get(r.0 as usize) {
            Some(Some(Known::Heap(o))) => Some(*o),
            // A guess, used in frame-mode code only (a native frame finds its own slots by
            // their address): the object table first, the runtime when it is wrong.
            Some(Some(Known::LikelyHeap)) if self.nat.is_none() => Some(None),
            _ => None,
        });
        if let Some(Some(o)) = heap {
            // An object in hand: only the bounds of the access.
            let (ev, nv) = (self.op(extra), self.op(n));
            let off = self.b.ins().iadd(o.off, ev);
            let okc = self.in_range(off, nv, o.len);
            self.guard(okc, slow);
            return self.b.ins().iadd(o.ptr, off);
        }
        if heap.is_some() && frame.is_none() {
            // A heap object, in no frame, temporary area, instance data or constant: its entry.
            let (ev, nv) = (self.op(extra), self.op(n));
            let hi = self.b.ins().ushr_imm_s(a, 32);
            let lo = self.lo32(a);
            let off = self.b.ins().iadd(lo, ev);
            let done = self.b.create_block();
            let p = self.b.append_block_param(done, I64);
            self.frame_object_try(hi, off, nv, done, slow);
            let miss = self.b.create_block();
            self.b.set_cold_block(miss);
            self.obj_try(hi, off, nv, write, done, miss);
            self.b.switch_to_block(miss);
            self.host_call(a, ev, nv, write, done, slow);
            self.b.switch_to_block(done);
            self.nonnull(p, nv, slow);
            return p;
        }
        // A constant never changes: a read is from a copy of its own.
        if !write
            && let Some(r) = reg
            && let Some(Some(Known::Const(k, o))) = self.known.get(r.0 as usize).copied()
            && let Some(&(gv, len)) = self.imp.consts.get(&k)
        {
            let (ev, nv) = (self.op(extra), self.op(n));
            let off = self.b.ins().iadd_imm_s(ev, o as i64);
            let lenv = self.c64(len as i64);
            let okc = self.in_range(off, nv, lenv);
            self.guard(okc, slow);
            let base = self.b.ins().symbol_value(I64, gv);
            return self.b.ins().iadd(base, off);
        }
        // The temporary area, the instance data (reading) and the frames of enclosing
        // subprograms (frame-mode code), whose space is known: the view's bytes, no lookup.
        let area = reg.and_then(|r| match self.known.get(r.0 as usize) {
            Some(Some(Known::Temp)) => Some((MEM_TEMP, MEM_TEMP_LEN)),
            Some(Some(Known::Inst(_) | Known::InstAny)) if !write => Some((MEM_INST, MEM_INST_LEN)),
            Some(Some(Known::Up(d))) if self.nat.is_none() => Some((
                MEM_UP_SLOTS + 8 * u64::from(*d - 1),
                MEM_UP_LEN + 8 * u64::from(*d - 1),
            )),
            _ => None,
        });
        if let Some((base_f, len_f)) = area {
            let (ev, nv) = (self.op(extra), self.op(n));
            let lo = self.lo32(a);
            let off = self.b.ins().iadd(lo, ev);
            let len = self.mem_ld(len_f);
            let okc = self.in_range(off, nv, len);
            self.guard(okc, slow);
            let base = self.mem_ld(base_f);
            return self.b.ins().iadd(base, off);
        }
        if let Some(o) = frame {
            // A composite variable in the frame is tested against itself, not the frame.
            let obj_end = self
                .objs
                .iter()
                .find(|&&(s, e)| u64::from(s) <= o && o < u64::from(e))
                .map(|&(_, e)| u64::from(e));
            // Within the frame whatever the frame: no check.
            if let (Op::C(e), Op::C(k)) = (extra, n)
                && o.checked_add(e)
                    .and_then(|x| x.checked_add(k))
                    .is_some_and(|end| end <= obj_end.unwrap_or(self.frame_len))
            {
                let slots = self.slots();
                return self.b.ins().iadd_imm_s(slots, (o + e) as i64);
            }
            let (ev, nv) = (self.op(extra), self.op(n));
            // `extra` is below 2^63, the sum cannot wrap.
            let off = self.b.ins().iadd_imm_s(ev, o as i64);
            let len = if let Some(e) = obj_end {
                self.c64(e as i64)
            } else if self.nat.is_some() {
                self.c64(self.frame_len as i64)
            } else {
                self.mem_ld(MEM_SLOTS_LEN)
            };
            let okc = self.in_range(off, nv, len);
            self.guard(okc, slow);
            let slots = self.slots();
            return self.b.ins().iadd(slots, off);
        }
        let (extra, n) = (self.op(extra), self.op(n));
        if self.nat.is_none() {
            // Frame-mode code asks the runtime (`Mem::find`): the chain of tests inline at every
            // access was most of the code of a process (the reference lowering does the same,
            // #634). An address that is probably in the temporary area (a call's result, the words
            // loaded from it) gets that one test first, as there (#711).
            let likely = reg.is_some_and(|r| {
                matches!(self.known.get(r.0 as usize), Some(Some(Known::LikelyTemp)))
            });
            let done = self.b.create_block();
            let p = self.b.append_block_param(done, I64);
            {
                let hi = self.b.ins().ushr_imm_s(a, 32);
                let lo = self.lo32(a);
                let off = self.b.ins().iadd(lo, extra);
                self.frame_object_try(hi, off, n, done, slow);
            }
            // In a nested subprogram: a variable of the enclosing frame passed by reference, as
            // `Mem::find` asks for it, before the object table misses and the runtime is called.
            if self.nested {
                let hi = self.b.ins().ushr_imm_s(a, 32);
                let lo = self.lo32(a);
                let off = self.b.ins().iadd(lo, extra);
                let up = self.mem_ld(MEM_UP);
                let is = self.b.ins().icmp(IntCC::Equal, hi, up);
                let len = self.mem_ld(MEM_UP_LEN);
                let okc = self.in_range(off, n, len);
                let okc = self.b.ins().band(okc, is);
                let (fast, miss) = (self.b.create_block(), self.b.create_block());
                self.brif_split(okc, fast, miss);
                self.b.switch_to_block(fast);
                let base = self.mem_ld(MEM_UP_SLOTS);
                let pf = self.b.ins().iadd(base, off);
                self.b.ins().jump(done, &[BlockArg::Value(pf)]);
                self.b.switch_to_block(miss);
            }
            if likely {
                let hi = self.b.ins().ushr_imm_s(a, 32);
                let lo = self.lo32(a);
                let off = self.b.ins().iadd(lo, extra);
                let is_t = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::Equal, hi, i64::from(space::TEMP) << 29);
                let len = self.mem_ld(MEM_TEMP_LEN);
                let okc = self.in_range(off, n, len);
                let okc = self.b.ins().band(okc, is_t);
                let (fast, miss) = (self.b.create_block(), self.b.create_block());
                self.brif_split(okc, fast, miss);
                self.b.switch_to_block(fast);
                let base = self.mem_ld(MEM_TEMP);
                let pf = self.b.ins().iadd(base, off);
                self.b.ins().jump(done, &[BlockArg::Value(pf)]);
                self.b.switch_to_block(miss);
            }
            // The object table (heap objects and constants found before: most of what the runtime
            // finds), then the runtime.
            {
                let hi = self.b.ins().ushr_imm_s(a, 32);
                let lo = self.lo32(a);
                let off = self.b.ins().iadd(lo, extra);
                let miss = self.b.create_block();
                self.b.set_cold_block(miss);
                self.obj_try(hi, off, n, write, done, miss);
                self.b.switch_to_block(miss);
            }
            self.host_call(a, extra, n, write, done, slow);
            self.b.switch_to_block(done);
            self.nonnull(p, n, slow);
            return p;
        }
        // A native frame, by the address's space: a frame address is its own slots, the slots of
        // the native frames below it or the interpreter's top frame; the temporary area and
        // (reading) the instance data are their views; anything else (and what those miss) the
        // object table, then `yavs_rt_host`.
        let hi = self.b.ins().ushr_imm_s(a, 32);
        let lo = self.lo32(a);
        let off = self.b.ins().iadd(lo, extra);
        let done = self.b.create_block();
        let p = self.b.append_block_param(done, I64);
        let (depth, slots) = self.nat.as_ref().map(|n| (n.depth, n.slots)).expect("nat");
        let closed = self.nat.as_ref().is_some_and(|n| n.closed.is_some());
        let (fr, nf, objb) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let is_fr = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, a, 1 << (32 + 29));
        debug_assert_eq!(space::FRAME, 0);
        self.brif_split(is_fr, fr, nf);
        self.b.switch_to_block(fr);
        // No address of a closed frame is of unknown space.
        if !closed {
            let (own, other) = (self.b.create_block(), self.b.create_block());
            let is_own = self.b.ins().icmp(IntCC::Equal, hi, depth);
            self.brif_split(is_own, own, other);
            self.b.switch_to_block(own);
            let flen = self.c64(self.frame_len as i64);
            let okc = self.in_range(off, n, flen);
            self.guard(okc, slow);
            let pown = self.b.ins().iadd(slots, off);
            self.b.ins().jump(done, &[BlockArg::Value(pown)]);
            self.b.switch_to_block(other);
        }
        self.frame_object_try(hi, off, n, done, slow);
        let (up, rest) = (self.b.create_block(), self.b.create_block());
        let top = self.mem_ld(MEM_FRAME_IDX);
        let above = self.b.ins().icmp(IntCC::UnsignedGreaterThan, hi, top);
        let below = self.b.ins().icmp(IntCC::UnsignedLessThan, hi, depth);
        let between = self.b.ins().band(above, below);
        self.brif_split(between, up, rest);
        self.b.switch_to_block(up);
        let tab = self.mem_ld(MEM_NSLOTS);
        let eo = self.b.ins().imul_imm_s(hi, 16);
        let ent = self.b.ins().iadd(tab, eo);
        let sp = self.b.ins().load(I64, MemFlagsData::trusted(), ent, 0);
        let len = self.b.ins().load(I64, MemFlagsData::trusted(), ent, 8);
        let okc = self.in_range(off, n, len);
        self.guard(okc, slow);
        let pup = self.b.ins().iadd(sp, off);
        self.b.ins().jump(done, &[BlockArg::Value(pup)]);
        self.b.switch_to_block(rest);
        let fh = self.mem_ld(MEM_FRAME);
        let is = self.b.ins().icmp(IntCC::Equal, hi, fh);
        self.view_try(is, off, n, MEM_SLOTS, MEM_SLOTS_LEN, done, objb);
        self.b.switch_to_block(nf);
        let is = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, hi, i64::from(space::TEMP) << 29);
        if write {
            self.view_try(is, off, n, MEM_TEMP, MEM_TEMP_LEN, done, objb);
        } else {
            let ni = self.b.create_block();
            self.view_try(is, off, n, MEM_TEMP, MEM_TEMP_LEN, done, ni);
            self.b.switch_to_block(ni);
            let is = self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, hi, i64::from(space::INST) << 29);
            self.view_try(is, off, n, MEM_INST, MEM_INST_LEN, done, objb);
        }
        self.b.switch_to_block(objb);
        let miss = self.b.create_block();
        self.obj_try(hi, off, n, write, done, miss);
        self.b.switch_to_block(miss);
        self.b.set_cold_block(miss);
        self.host_call(a, extra, n, write, done, slow);
        self.b.switch_to_block(done);
        self.nonnull(p, n, slow);
        p
    }

    /// `yavs_rt_host` for an access, in the block a lookup missed in: jumps to `done` with the
    /// host pointer; 0 (not available) takes the slow path, here or at `nonnull`.
    fn host_call(
        &mut self,
        a: Value,
        extra: Value,
        n: Value,
        write: bool,
        done: Block,
        slow: Block,
    ) {
        let w = self.c32(u32::from(write));
        // A native frame rarely gets here; frame-mode code often, where the stub's saves would cost
        // more than the spills they spare (Microwatt).
        let ph = if self.nat.is_some() {
            self.b
                .ins()
                .call(self.imp.cold_host, &[self.env, self.mem, a, extra, n, w]);
            self.mem_ld(MEM_COLD_RET)
        } else {
            let c = self
                .b
                .ins()
                .call(self.imp.host, &[self.env, self.mem, a, extra, n, w]);
            self.b.inst_results(c)[0]
        };
        if self.const_of(n).is_some_and(|k| k > 0) {
            let nn = self.b.ins().icmp_imm_s(IntCC::NotEqual, ph, 0);
            self.guard(nn, slow);
        }
        self.b.ins().jump(done, &[BlockArg::Value(ph)]);
    }

    /// The test of a lookup's result `p` at its join. An access of a constant size above 0 needs
    /// none: every region's test passed with that many bytes, so the region has a pointer, and
    /// `host_call` tested its own result.
    fn nonnull(&mut self, p: Value, n: Value, slow: Block) {
        if !self.const_of(n).is_some_and(|k| k > 0) {
            let nn = self.b.ins().icmp_imm_s(IntCC::NotEqual, p, 0);
            self.guard(nn, slow);
        }
    }

    /// The view at `base_f`, `len_f` of `Mem` when `is` and the access lies within it: jumps to
    /// `done` with the host pointer, to `miss` otherwise.
    #[allow(clippy::too_many_arguments)]
    fn view_try(
        &mut self,
        is: Value,
        off: Value,
        n: Value,
        base_f: u64,
        len_f: u64,
        done: Block,
        miss: Block,
    ) {
        let len = self.mem_ld(len_f);
        let inside = self.in_range(off, n, len);
        let okc = self.b.ins().band(is, inside);
        let fast = self.b.create_block();
        self.brif_split(okc, fast, miss);
        self.b.switch_to_block(fast);
        let base = self.mem_ld(base_f);
        let pf = self.b.ins().iadd(base, off);
        self.b.ins().jump(done, &[BlockArg::Value(pf)]);
    }

    /// A composite variable of the root frame by its address (`yavs_ir::FRAME_OBJECT`, high half
    /// `hi`): its start and length are in the address. Goes on in a new block for any other.
    fn frame_object_try(&mut self, hi: Value, off: Value, n: Value, done: Block, slow: Block) {
        let top = self.b.ins().ushr_imm_s(hi, 28);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, top, 1);
        let (obj, other) = (self.b.create_block(), self.b.create_block());
        self.brif_split(is, obj, other);
        self.b.switch_to_block(obj);
        let start = self.b.ins().ushr_imm_s(hi, 12);
        let start = self.b.ins().band_imm_s(start, 0xffff);
        let start = self.b.ins().ishl_imm_s(start, 3);
        let len = self.b.ins().band_imm_s(hi, 0xfff);
        let len = self.b.ins().ishl_imm_s(len, 3);
        let okc = self.in_range(off, n, len);
        self.guard(okc, slow);
        let root = self.mem_ld(MEM_ROOT_SLOTS);
        let base = self.b.ins().iadd(root, start);
        let p = self.b.ins().iadd(base, off);
        self.b.ins().jump(done, &[BlockArg::Value(p)]);
        self.b.switch_to_block(other);
    }

    /// Whether `n` bytes at offset `off` lie within `len` bytes. A constant `n`: one compare of the
    /// end (`off` is below 2^63 + 2^32, `host`'s `extra` below 2^63, so the sum does not wrap).
    fn in_range(&mut self, off: Value, n: Value, len: Value) -> Value {
        if let Some(k) = self.const_of(n)
            && (0..1 << 31).contains(&k)
        {
            let end = self.b.ins().iadd_imm_s(off, k);
            return self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, end, len);
        }
        let fits = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, n, len);
        let rest = self.b.ins().isub(len, n);
        let inside = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, off, rest);
        self.b.ins().band(fits, inside)
    }

    /// The object table's entry for the access (the objects found before: heap objects a `Deref`
    /// found, a process's heap variables): one load and compare, as the LLVM generator does. Jumps
    /// to `done` with the host pointer on a hit, to `miss` otherwise.
    fn obj_try(&mut self, hi: Value, off: Value, n: Value, write: bool, done: Block, miss: Block) {
        let (ent, want) = self.obj_key(hi);
        let ehi = self.b.ins().load(I64, self.mf, ent, MEM_OBJS as i32);
        let mut hit = self.b.ins().icmp(IntCC::Equal, ehi, want);
        if write {
            let w = self
                .b
                .ins()
                .load(I64, self.mf, ent, (MEM_OBJS + OBJ_W) as i32);
            let w = self.b.ins().icmp_imm_s(IntCC::NotEqual, w, 0);
            hit = self.b.ins().band(hit, w);
        }
        let optr = self
            .b
            .ins()
            .load(I64, self.mf, ent, (MEM_OBJS + OBJ_PTR) as i32);
        let olen = self
            .b
            .ins()
            .load(I64, self.mf, ent, (MEM_OBJS + OBJ_LEN) as i32);
        let ok = self.in_range(off, n, olen);
        let ok = self.b.ins().band(hit, ok);
        let obj = self.b.create_block();
        self.brif_split(ok, obj, miss);
        self.b.switch_to_block(obj);
        let p3 = self.b.ins().iadd(optr, off);
        self.b.ins().jump(done, &[BlockArg::Value(p3)]);
    }

    /// The entry `Mem::slot` gives the object of high half `hi` and the key it has there: from the
    /// word of its space (`Mem::keys`), the tag in the high half, the entry offset in the low.
    fn obj_key(&mut self, hi: Value) -> (Value, Value) {
        let sp = self.b.ins().ushr_imm_s(hi, 29);
        let k = self.b.ins().ishl_imm_s(sp, 3);
        let p = self.b.ins().iadd(self.mem, k);
        let w = self.b.ins().load(I64, self.mf, p, MEM_KEYS as i32);
        let at = self.b.ins().ishl_imm_s(hi, i64::from(OBJ_SHIFT));
        let eo = self.b.ins().bxor(at, w);
        let eo = self.b.ins().band_imm_s(eo, KEY_OFF as i64);
        let tk = self.b.ins().band_imm_s(w, !KEY_OFF as i64);
        (self.b.ins().iadd(self.mem, eo), self.b.ins().bor(hi, tk))
    }

    /// The tag of the heaps' objects, in the high half (`Mem::keys`).
    fn heap_tag(&mut self) -> Value {
        let w = self.mem_ld(MEM_KEYS + 8 * u64::from(space::HEAP));
        self.b.ins().band_imm_s(w, !KEY_OFF as i64)
    }

    /// The host pointer and length of the object in table entry `ent`.
    fn ent_obj(&mut self, ent: Value) -> (Value, Value) {
        let p = self
            .b
            .ins()
            .load(I64, self.mf, ent, (MEM_OBJS + OBJ_PTR) as i32);
        let l = self
            .b
            .ins()
            .load(I64, self.mf, ent, (MEM_OBJS + OBJ_LEN) as i32);
        (p, l)
    }

    /// `left, right, dir` of dimension `dim` of the descriptor `dope` points to, when that is a
    /// descriptor of the constant pool with a direction word of 0 or 1 and a range that is not
    /// empty.
    fn const_dim(&self, dope: Reg, dim: u32) -> Option<(i64, i64, i64)> {
        let Some(Some(Known::Const(k, o))) = self.known.get(dope.0 as usize).copied() else {
            return None;
        };
        let Some(yavs_ir::ConstData::Bytes(bytes)) = self.prog.consts.get(k) else {
            return None;
        };
        let at = usize::try_from(o).ok()?.checked_add(24 * dim as usize)?;
        let w = |i: usize| -> Option<i64> {
            let b = bytes.get(at + 8 * i..at + 8 * i + 8)?;
            Some(i64::from_le_bytes(b.try_into().ok()?))
        };
        let (l, r, dir) = (w(0)?, w(1)?, w(2)?);
        let ok = match dir {
            0 => l <= r,
            1 => r <= l,
            _ => false,
        };
        ok.then_some((l, r, dir))
    }

    /// The byte `r` points to when that is in the constant pool.
    fn const_byte(&self, r: Reg) -> Option<u8> {
        let Some(Some(Known::Const(k, o))) = self.known.get(r.0 as usize).copied() else {
            return None;
        };
        match self.prog.consts.get(k) {
            Some(yavs_ir::ConstData::Bytes(bytes)) => bytes.get(usize::try_from(o).ok()?).copied(),
            _ => None,
        }
    }

    /// The position of `i` in a dimension. One arm per direction: up (0), l <= i <= r, position
    /// i - l; down (1), r <= i <= l, position l - i; any other direction word, and an empty range,
    /// are the interpreter's error.
    fn pos_in(&mut self, (l, r, dir): (Value, Value, Value), i: Value, slow: Block) -> Value {
        let (upb, other, dnb, cont) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let v = self.b.append_block_param(cont, I64);
        let is_up = self.b.ins().icmp_imm_s(IntCC::Equal, dir, 0);
        self.brif_split(is_up, upb, other);
        for (bb, lo, hi) in [(upb, l, r), (dnb, r, l)] {
            self.b.switch_to_block(bb);
            // As the interpreter: `lo <= i <= hi` leaves out an empty range too.
            let above = self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, i, lo);
            let below = self.b.ins().icmp(IntCC::SignedLessThanOrEqual, i, hi);
            let okv = self.b.ins().band(above, below);
            self.guard(okv, slow);
            let rel = if bb == upb {
                self.b.ins().isub(i, l)
            } else {
                self.b.ins().isub(l, i)
            };
            self.b.ins().jump(cont, &[BlockArg::Value(rel)]);
            if bb == upb {
                self.b.switch_to_block(other);
                let is_dn = self.b.ins().icmp_imm_s(IntCC::Equal, dir, 1);
                self.brif_split(is_dn, dnb, slow);
            }
        }
        self.start(cont);
        v
    }

    /// The start position of the slice `x, y, w` of a dimension `l, r, d`: 0 for a null slice,
    /// which checks nothing; else both ends inside the range and the slice's direction its own.
    fn slice_in(
        &mut self,
        (l, r, d): (Value, Value, Value),
        (x, y, w): (Value, Value, Value),
        slow: Block,
    ) -> Value {
        let wd = self.b.ins().icmp_imm_s(IntCC::Equal, w, 1);
        let lt = self.b.ins().icmp(IntCC::SignedLessThan, x, y);
        let gt = self.b.ins().icmp(IntCC::SignedGreaterThan, x, y);
        let null = self.b.ins().select(wd, lt, gt);
        let down = self.b.ins().icmp_imm_s(IntCC::Equal, d, 1);
        let lo = self.b.ins().select(down, r, l);
        let hi = self.b.ins().select(down, l, r);
        let dir_ok = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, d, 1);
        let same = self.b.ins().icmp(IntCC::Equal, w, d);
        let nonempty = self.b.ins().icmp(IntCC::SignedLessThanOrEqual, lo, hi);
        let span = self.b.ins().isub(hi, lo);
        let (rx, ry) = (self.b.ins().isub(x, lo), self.b.ins().isub(y, lo));
        let ix = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, rx, span);
        let iy = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, ry, span);
        let okv = self.b.ins().band(dir_ok, same);
        let okv = self.b.ins().band(okv, nonempty);
        let okv = self.b.ins().band(okv, ix);
        let okv = self.b.ins().band(okv, iy);
        let okv = self.b.ins().bor(null, okv);
        self.guard(okv, slow);
        let up = self.b.ins().isub(x, l);
        let dn = self.b.ins().isub(l, x);
        let pos = self.b.ins().select(down, dn, up);
        let zero = self.c64(0);
        self.b.ins().select(null, zero, pos)
    }

    /// `left, right, dir` of the descriptor dimension at `p`.
    fn dope_words(&mut self, p: Value) -> (Value, Value, Value) {
        let nf = self.gf;
        (
            self.b.ins().load(I64, nf, p, 0),
            self.b.ins().load(I64, nf, p, 8),
            self.b.ins().load(I64, nf, p, 16),
        )
    }

    /// The length of the descriptor dimension at `dope + off` as `yavs_ir::dim_len`, and
    /// whether it fits a u64 (`dim_len` is not `None`).
    fn dim_len(&mut self, dope: Value, reg: Reg, off: u64, slow: Block) -> (Value, Value) {
        let p = self.host(dope, Some(reg), Op::C(off), Op::C(24), false, slow);
        let (l, r, dir) = self.dope_words(p);
        self.len_of(l, r, dir)
    }

    /// `yavs_ir::dim_len(l, r, dir == 1)` and whether it is not `None`.
    fn len_of(&mut self, l: Value, r: Value, dir: Value) -> (Value, Value) {
        let down = self.b.ins().icmp_imm_s(IntCC::Equal, dir, 1);
        let lo = self.b.ins().select(down, r, l);
        let hi = self.b.ins().select(down, l, r);
        let empty = self.b.ins().icmp(IntCC::SignedLessThan, hi, lo);
        // hi - lo is exact as a u64 when hi >= lo; + 1 wraps only for the full i64 range.
        let d = self.b.ins().isub(hi, lo);
        let n = self.b.ins().iadd_imm_s(d, 1);
        let nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, n, 0);
        let fits = self.b.ins().bor(empty, nz);
        let zero = self.c64(0);
        (self.b.ins().select(empty, zero, n), fits)
    }

    /// `Inst::DopeLen`: one arm per direction as `Inst::Pos`, the other values of the direction word
    /// counted as up, as `len_of`. A length above `i64::MAX` (`hi - lo + 1` not above 0 with
    /// `hi >= lo`: as a u64 it is exact except for the full i64 range) is the interpreter's error.
    fn dope_len(&mut self, dope: Value, reg: Reg, off: u64, slow: Block) -> Value {
        let p = self.host(dope, Some(reg), Op::C(off), Op::C(24), false, slow);
        let (l, r, dir) = self.dope_words(p);
        let (dn, up, cont) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let v = self.b.append_block_param(cont, I64);
        let z = self.c64(0);
        let is_dn = self.b.ins().icmp_imm_s(IntCC::Equal, dir, 1);
        self.b.ins().brif(is_dn, dn, &[], up, &[]);
        for (bb, lo, hi) in [(up, l, r), (dn, r, l)] {
            self.b.switch_to_block(bb);
            let go = self.b.create_block();
            let empty = self.b.ins().icmp(IntCC::SignedLessThan, hi, lo);
            self.b
                .ins()
                .brif(empty, cont, &[BlockArg::Value(z)], go, &[]);
            self.b.switch_to_block(go);
            let d = self.b.ins().isub(hi, lo);
            let n = self.b.ins().iadd_imm_s(d, 1);
            let okn = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThan, n, 0);
            self.guard(okn, slow);
            self.b.ins().jump(cont, &[BlockArg::Value(n)]);
        }
        self.start(cont);
        v
    }

    /// The 32-byte bit-plane block holding element `idx` of the logic array at `base`, and the
    /// element's bit position in each plane word.
    fn logic_word(&mut self, base: Reg, idx: Reg, write: bool, slow: Block) -> (Value, Value) {
        let i = self.ld(idx);
        let blk = self.b.ins().ushr_imm_s(i, 6);
        let off = self.b.ins().ishl_imm_s(blk, 5);
        let a = self.ld(base);
        let p = self.host(a, Some(base), Op::V(off), Op::C(32), write, slow);
        (p, self.b.ins().band_imm_s(i, 63))
    }

    /// `lcopy_inline` with `k` (1 to 64), `s0` and `d0` (under 64) known: constant shifts and
    /// masks, the second block only where the run has one. The source planes are read first
    /// (the ranges may overlap), the destination bits outside the run stay.
    fn lcopy_const(&mut self, pd: Value, d0: u64, ps: Value, s0: u64, k: u64) {
        let gf = self.gf;
        let low = u64::MAX >> (64 - k);
        let (two_s, two_d) = (s0 + k > 64, d0 + k > 64);
        // In the same place in one block: no shift on either side, the mask is the hole.
        let same = s0 == d0 && !two_s;
        let mut vals = [None; 4];
        let fwd = self.fwd.take();
        for (plane, v) in vals.iter_mut().enumerate() {
            let at = plane as i32 * 8;
            let mut x = match fwd {
                Some(w) => w[plane],
                None => self.b.ins().load(I64, gf, ps, at),
            };
            if same {
                if k != 64 {
                    x = self.b.ins().band_imm_s(x, (low << s0) as i64);
                }
            } else {
                if s0 != 0 {
                    x = self.b.ins().ushr_imm_s(x, s0 as i64);
                }
                if two_s {
                    let h = self.b.ins().load(I64, gf, ps, 32 + at);
                    let h = self.b.ins().ishl_imm_s(h, (64 - s0) as i64);
                    x = self.b.ins().bor(x, h);
                }
                // A run that ends at the top of its word has nothing above it.
                if k != 64 && s0 + k != 64 {
                    x = self.b.ins().band_imm_s(x, low as i64);
                }
            }
            *v = Some(x);
        }
        for (plane, v) in vals.into_iter().enumerate() {
            let (at, x) = (plane as i32 * 8, v.expect("set above"));
            if same || !two_d {
                let put = if same || d0 == 0 {
                    x
                } else {
                    self.b.ins().ishl_imm_s(x, d0 as i64)
                };
                let out = if k == 64 {
                    put
                } else {
                    let old = self.b.ins().load(I64, gf, pd, at);
                    let kept = self.b.ins().band_imm_s(old, !(low << d0) as i64);
                    self.b.ins().bor(kept, put)
                };
                self.b.ins().store(gf, out, pd, at);
            } else {
                let cut = 64 - d0;
                let old = self.b.ins().load(I64, gf, pd, at);
                let kept = self.b.ins().band_imm_s(old, ((1u64 << d0) - 1) as i64);
                let put = self.b.ins().ishl_imm_s(x, d0 as i64);
                let lo = self.b.ins().bor(kept, put);
                self.b.ins().store(gf, lo, pd, at);
                let old = self.b.ins().load(I64, gf, pd, 32 + at);
                let kept = self
                    .b
                    .ins()
                    .band_imm_s(old, !((1u64 << (k - cut)) - 1) as i64);
                let put = self.b.ins().ushr_imm_s(x, cut as i64);
                let hi = self.b.ins().bor(kept, put);
                self.b.ins().store(gf, hi, pd, 32 + at);
            }
        }
    }

    /// `Inst::LCopy` of `k` (1 to 64) elements from bit `s0` of the one or two plane blocks at
    /// `ps` (`ns` of them) to bit `d0` of those at `pd` (`nd`), as `copy_bits` does: the source
    /// planes are read first (the ranges may overlap), the destination bits outside the copied
    /// range stay. `nd` and `d0` `None`: the run starts the destination's first block, its only
    /// one.
    #[allow(clippy::too_many_arguments)]
    fn lcopy_inline(
        &mut self,
        pd: Value,
        nd_d0: Option<(Value, Value)>,
        ps: Value,
        ns: Value,
        s0: Value,
        k: Value,
    ) {
        let gf = self.gf;
        let full = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, k, 64);
        let one = self.c64(1);
        let sh = self.b.ins().ishl(one, k);
        let low = self.b.ins().iadd_imm_s(sh, -1);
        let ones = self.c64(-1);
        let mask = self.b.ins().select(full, ones, low);
        let two_s = self.b.ins().icmp_imm_s(IntCC::Equal, ns, 2);
        let zero = self.c64(0);
        // The word of the second block, or 0 without one (block 0 is read again in its place, so
        // nothing past the run is touched).
        let high = |g: &mut Self, p: Value, plane: i32, two: Value| -> Value {
            let b1 = g.b.ins().iadd_imm_s(p, 32);
            let hp = g.b.ins().select(two, b1, p);
            let h = g.b.ins().load(I64, gf, hp, plane * 8);
            g.b.ins().select(two, h, zero)
        };
        // `x << (64 - s)` and `x >> (64 - s)` for `s` in 0..64 as two shifts (`63 - s` is
        // `s ^ 63`): 0 at `s = 0`, never a shift by 64, which Cranelift takes modulo 64.
        let up = |g: &mut Self, x: Value, s: Value| {
            let c = g.b.ins().bxor_imm_s(s, 63);
            let x = g.b.ins().ishl_imm_s(x, 1);
            g.b.ins().ishl(x, c)
        };
        let down = |g: &mut Self, x: Value, s: Value| {
            let c = g.b.ins().bxor_imm_s(s, 63);
            let x = g.b.ins().ushr_imm_s(x, 1);
            g.b.ins().ushr(x, c)
        };
        let mut vals = [zero; 4];
        let fwd = self.fwd.take();
        for (plane, v) in vals.iter_mut().enumerate() {
            if let Some(w) = fwd {
                // The words of a result: its elements from bit 0, one block.
                *v = self.b.ins().band(w[plane], mask);
                continue;
            }
            let lo = self.b.ins().load(I64, gf, ps, plane as i32 * 8);
            let hi = high(self, ps, plane as i32, two_s);
            let lo = self.b.ins().ushr(lo, s0);
            let hi = up(self, hi, s0);
            let w = self.b.ins().bor(lo, hi);
            *v = self.b.ins().band(w, mask);
        }
        let Some((nd, d0)) = nd_d0 else {
            // One block from its first element: the bits above the run stay.
            let keep = self.b.ins().bnot(mask);
            for (plane, v) in vals.iter().enumerate() {
                let at = plane as i32 * 8;
                let old = self.b.ins().load(I64, gf, pd, at);
                let kept = self.b.ins().band(old, keep);
                let lo = self.b.ins().bor(kept, *v);
                self.b.ins().store(gf, lo, pd, at);
            }
            return;
        };
        let two_d = self.b.ins().icmp_imm_s(IntCC::Equal, nd, 2);
        let hole = self.b.ins().ishl(mask, d0);
        let keep = self.b.ins().bnot(hole);
        let hole1 = down(self, mask, d0);
        let keep1 = self.b.ins().bnot(hole1);
        for (plane, v) in vals.iter().enumerate() {
            let at = plane as i32 * 8;
            let old = self.b.ins().load(I64, gf, pd, at);
            let kept = self.b.ins().band(old, keep);
            let put = self.b.ins().ishl(*v, d0);
            let lo = self.b.ins().bor(kept, put);
            self.b.ins().store(gf, lo, pd, at);
        }
        // The second block, when the destination has one: one branch for the four planes.
        let (hi_bb, done) = (self.b.create_block(), self.b.create_block());
        self.brif_split(two_d, hi_bb, done);
        self.b.switch_to_block(hi_bb);
        for (plane, v) in vals.iter().enumerate() {
            let at = plane as i32 * 8;
            let old = self.b.ins().load(I64, gf, pd, 32 + at);
            let kept = self.b.ins().band(old, keep1);
            let put = down(self, *v, d0);
            let hi = self.b.ins().bor(kept, put);
            self.b.ins().store(gf, hi, pd, 32 + at);
        }
        self.b.ins().jump(done, &[]);
        self.b.switch_to_block(done);
    }

    /// `n` zeroed bytes of temporary memory as `Machine::temp_alloc` makes them: the address,
    /// taking `slow` when the area must grow or exceeds 4 GiB.
    fn temp_alloc(&mut self, n: Value, slow: Block) -> (Value, Value) {
        self.temp_alloc_z(n, slow, true)
    }

    /// `temp_alloc`; `zero` false leaves the bytes of an object of a known size as they are (the
    /// pad before it is zeroed): for one that is written whole before anything reads it.
    fn temp_alloc_z(&mut self, n: Value, slow: Block, zero: bool) -> (Value, Value) {
        let len = self.mem_ld(MEM_TEMP_LEN);
        let off = self.b.ins().iadd_imm_s(len, 7);
        let off = self.b.ins().band_imm_s(off, !7_i64);
        let end = self.b.ins().iadd(off, n);
        // The capacity is below 4 GiB (`TierFrame::temp_cap`), so `end` fits in it only when it does
        // not wrap, and a size within the capacity cannot wrap it.
        let cap = self.mem_ld(MEM_TEMP_CAP);
        let fits = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, end, cap);
        let good = if self
            .const_of(n)
            .is_some_and(|k| (0..=0xffff_ffff).contains(&k))
        {
            fits
        } else {
            let small = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, n, cap);
            self.b.ins().band(fits, small)
        };
        self.guard(good, slow);
        let temp = self.mem_ld(MEM_TEMP);
        let at = self.b.ins().iadd(temp, len);
        let ptr = self.b.ins().iadd(temp, off);
        // Bytes of the pad up to the aligned start are zeroed too: one word at `len` does it when the
        // object has a word of its own to cover the rest of it.
        match self.const_of(n) {
            // A known size is zeroed by stores, not a call.
            Some(k) if (8..=192).contains(&k) => {
                let z = self.c64(0);
                self.b.ins().store(self.gf, z, at, 0);
                if zero {
                    self.zero_range(ptr, 0, k.min(128) as u64);
                    self.zero_range(ptr, 128, k as u64);
                }
            }
            Some(k) if (1..8).contains(&k) => {
                let (even, odd, merge) = (
                    self.b.create_block(),
                    self.b.create_block(),
                    self.b.create_block(),
                );
                let aligned = self.b.ins().icmp(IntCC::Equal, off, len);
                self.brif_split(aligned, even, odd);
                self.b.switch_to_block(even);
                self.zero_range(at, 0, k as u64);
                self.b.ins().jump(merge, &[]);
                self.b.switch_to_block(odd);
                let fill = self.b.ins().isub(end, len);
                self.b.ins().call(self.imp.zero, &[at, fill]);
                self.b.ins().jump(merge, &[]);
                self.b.switch_to_block(merge);
            }
            // A size known at run time: one plane block (32 bytes, a logic array of up to 64
            // elements) by stores too. A `memset` there made the reads that follow wait for its
            // stores (no forwarding): a fifth of the cycles of an adder process.
            // ponytail: one size only; a jump table over the small sizes if others show up.
            _ => {
                let (blk, other, merge) = (
                    self.b.create_block(),
                    self.b.create_block(),
                    self.b.create_block(),
                );
                let is32 = self.b.ins().icmp_imm_s(IntCC::Equal, n, 32);
                self.b.ins().brif(is32, blk, &[], other, &[]);
                self.b.switch_to_block(blk);
                let z = self.c64(0);
                self.b.ins().store(self.gf, z, at, 0);
                self.zero_range(ptr, 0, 32);
                self.b.ins().jump(merge, &[]);
                self.b.switch_to_block(other);
                let fill = self.b.ins().isub(end, len);
                self.b.ins().call(self.imp.zero, &[at, fill]);
                self.b.ins().jump(merge, &[]);
                self.b.switch_to_block(merge);
            }
        }
        self.mem_st(MEM_TEMP_LEN, end);
        let tag = (u64::from(space::TEMP) << 61) as i64;
        let addr = self.b.ins().bor_imm_s(off, tag);
        (addr, ptr)
    }

    /// The words `LayoutOf` writes for a layout known up to the descriptor's lengths, taking
    /// `slow` wherever `Ty::layout` would fail.
    fn layout_words(&mut self, sl: &StaticLayout, desc: Reg, slow: Block) -> Vec<Value> {
        let dims = match sl {
            StaticLayout::Words(_) => 0,
            StaticLayout::Array { dims, .. } => *dims,
        };
        // The interpreter reads the descriptor even when it has no bytes.
        let d = self.ld(desc);
        let p = self.host(
            d,
            Some(desc),
            Op::C(0),
            Op::C(u64::from(dims) * 24),
            false,
            slow,
        );
        let (el, logic) = match sl {
            StaticLayout::Words(w) => return w.iter().map(|&x| self.c64(x as i64)).collect(),
            StaticLayout::Array { elem, logic, .. } => (elem, *logic),
        };
        let mut count = self.c64(1);
        let mut okv = self.b.ins().iconst(I8, 1);
        for k in 0..i64::from(dims) {
            let q = self.b.ins().iadd_imm_s(p, k * 24);
            let (l, r, dir) = self.dope_words(q);
            let dir_ok = self
                .b
                .ins()
                .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, dir, 1);
            let (len, fits) = self.len_of(l, r, dir);
            let (m, o) = self.b.ins().umul_overflow(count, len);
            count = m;
            let no = self.b.ins().bxor_imm_s(o, 1);
            let t = self.b.ins().band(dir_ok, fits);
            let t = self.b.ins().band(t, no);
            okv = self.b.ins().band(okv, t);
        }
        let (count, size, align, stride) = if logic {
            let c = self.c64(el.count as i64);
            let (n, o) = self.b.ins().umul_overflow(count, c);
            let no = self.b.ins().bxor_imm_s(o, 1);
            okv = self.b.ins().band(okv, no);
            // div_ceil(n, 64) * 32 cannot overflow.
            let blocks = self.b.ins().ushr_imm_s(n, 6);
            let rest = self.b.ins().band_imm_s(n, 63);
            let part = self.b.ins().icmp_imm_s(IntCC::NotEqual, rest, 0);
            let part = self.b.ins().uextend(I64, part);
            let blocks = self.b.ins().iadd(blocks, part);
            let size = self.b.ins().ishl_imm_s(blocks, 5);
            (n, size, self.c64(8), self.c64(0))
        } else {
            let stride = el.size.next_multiple_of(el.align.max(1));
            let sc = self.c64(stride as i64);
            let (size, o) = self.b.ins().umul_overflow(sc, count);
            let no = self.b.ins().bxor_imm_s(o, 1);
            okv = self.b.ins().band(okv, no);
            (count, size, self.c64(el.align as i64), sc)
        };
        self.guard(okv, slow);
        vec![size, align, stride, count]
    }
}

/// What `Gen::ieee_native` computed.
enum Out {
    Scalar(Value),
    // Count, bits, and whether the bounds are `1 to n` (else `n - 1 downto 0`).
    Vector(Value, Value, bool),
    // Count, bits and the bounds (left, right, direction) of an operand.
    Bounds(Value, Value, Value, Value, Value),
    // Count, planes 0 and 1 of each block of 64 elements, bounds as `Vector`.
    Planes(Value, Vec<[Value; 2]>, bool),
}

/// The four planes of a block held in a slice.
fn four(p: &[Value]) -> [Value; 4] {
    [p[0], p[1], p[2], p[3]]
}

/// The `LogicOp` of a `std_logic_1164` gate.
fn gate_lop(g: yavs_ir::ieee::Gate) -> yavs_ir::LOp {
    use yavs_ir::LOp;
    use yavs_ir::ieee::Gate;
    match g {
        Gate::And => LOp::And,
        Gate::Nand => LOp::Nand,
        Gate::Or => LOp::Or,
        Gate::Nor => LOp::Nor,
        Gate::Xor => LOp::Xor,
        Gate::Xnor => LOp::Xnor,
    }
}

/// The mask of the low `n` bits of a word (all of them from 64).
fn low_bits(n: u64) -> u64 {
    if n >= 64 { !0 } else { (1 << n) - 1 }
}

/// A light `numeric_std` native computed in place (`yavs_rt::native::ieee_fast`): the
/// native's own fast path (`ieee::small`) on operands of 1 to 64 elements without a metavalue,
/// as the LLVM generator computes it (`Gen::ieee_fast`); any other operand, and every case that
/// warns or fails, runs the native.
impl Gen<'_> {
    /// An array operand (`data, left, right, dir` as values) of 1 to 64 elements that holds only
    /// `0 1 L H` (and, with `pure`, no `L` or `H`): `(n, bits, mask)`, taking `fb` for any other.
    fn small_operand(&mut self, r: &[Reg], pure: bool, fb: Block) -> (Value, Value, Value) {
        let (n, mask, w) = self.plane_operand(r, fb);
        let live = self.b.ins().band_not(w[1], w[3]);
        // `0 L`: plane 1 only; `1 H`: planes 0 and 1.
        let zero = self.b.ins().band_not(live, w[0]);
        let one = self.b.ins().band(live, w[0]);
        let both = self.b.ins().bor(zero, one);
        let all = self.b.ins().band(both, mask);
        let oka = self.b.ins().icmp(IntCC::Equal, all, mask);
        self.guard(oka, fb);
        if pure {
            // Plane 2 is the weak bit of `L` and `H`.
            let weak = self.b.ins().band(w[2], mask);
            let okw = self.b.ins().icmp_imm_s(IntCC::Equal, weak, 0);
            self.guard(okw, fb);
        }
        let bits = self.b.ins().band(one, mask);
        (n, bits, mask)
    }

    /// The four plane words an [`InPlace`] operand's temporary would hold: its `n` elements read
    /// at their offset in the source (two blocks where they straddle one), zero above; `slow` when
    /// the offset is out of the copy's range or `host` does not reach the bytes.
    fn in_place_words(&mut self, o: &InPlace, slow: Block) -> Vec<Value> {
        let off = self.ld(o.off);
        let small = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, off, 1 << 32);
        self.guard(small, slow);
        let sh = self.b.ins().band_imm_s(off, 63);
        let blk = self.b.ins().ushr_imm_s(off, 6);
        let at = self.b.ins().ishl_imm_s(blk, 5);
        let a = self.ld(o.src);
        let end = self.b.ins().iadd_imm_s(sh, o.n as i64);
        let two = self.b.ins().icmp_imm_s(IntCC::UnsignedGreaterThan, end, 64);
        // One lookup for both shapes, before the branch: a lookup inside it would leave values the
        // other way does not see (frame mode caches the frame's slots pointer).
        let (c32, c64) = (self.c64(32), self.c64(64));
        let len = self.b.ins().select(two, c64, c32);
        let p = self.host(a, Some(o.src), Op::V(at), Op::V(len), false, slow);
        let gf = self.gf;
        let lo: Vec<Value> = (0..4)
            .map(|k| {
                let w = self.b.ins().load(I64, gf, p, 8 * k);
                self.b.ins().ushr(w, sh)
            })
            .collect();
        let (two_b, done) = (self.b.create_block(), self.b.create_block());
        let ws: Vec<Value> = (0..4)
            .map(|_| self.b.append_block_param(done, I64))
            .collect();
        let args: Vec<BlockArg> = lo.iter().map(|&v| BlockArg::Value(v)).collect();
        self.b.ins().brif(two, two_b, &[], done, &args);
        // Straddling: the offset is at least 1, so `64 - sh` is a shift below 64.
        self.b.switch_to_block(two_b);
        let back = self.b.ins().isub(c64, sh);
        let hi: Vec<BlockArg> = (0..4)
            .map(|k| {
                let w1 = self.b.ins().load(I64, gf, p, 32 + 8 * k);
                let h = self.b.ins().ishl(w1, back);
                BlockArg::Value(self.b.ins().bor(lo[k as usize], h))
            })
            .collect();
        self.b.ins().jump(done, &hi);
        self.b.switch_to_block(done);
        let m = low_bits(o.n) as i64;
        ws.into_iter()
            .map(|w| self.b.ins().band_imm_s(w, m))
            .collect()
    }

    /// The temporaries of `ops` as their `Alloc` and `LCopy` would make them, each with the
    /// slow path of its own instruction (`in_place_operands` makes leaving there safe).
    fn make_temps(&mut self, f: &Func, ops: &[InPlace]) {
        // Frame mode: the stepped `LCopy` reads the temporary's address from the frame.
        let defer = std::mem::replace(&mut self.defer, false);
        for o in ops {
            let first = f.code[o.alloc as usize];
            let (slow, join) = self.slow_path(o.alloc, &first);
            match (o.size, first) {
                (Some(size), _) => {
                    let sz = self.ld(size);
                    let (a, _) = self.temp_alloc(sz, slow);
                    self.st(o.tmp, a);
                }
                (None, Inst::Zero { bytes, .. }) => {
                    let n = u64::from(bytes);
                    let a = self.ld(o.tmp);
                    let p = self.host(a, Some(o.tmp), Op::C(0), Op::C(n), true, slow);
                    self.zero_range(p, 0, n);
                }
                _ => self.bad = Some("in-place operand without its temporary".into()),
            }
            self.join(join);
            let (slow, join) = self.slow_path(o.copy, &f.code[o.copy as usize]);
            let w = self.in_place_words(o, slow);
            let t = self.ld(o.tmp);
            let p = self.host(t, Some(o.tmp), Op::C(0), Op::C(32), true, slow);
            let gf = self.gf;
            for (k, w) in w.into_iter().enumerate() {
                self.b.ins().store(gf, w, p, 8 * k as i32);
            }
            self.join(join);
        }
        self.defer = defer;
    }

    /// An array operand of 1 to 64 elements: `(n, mask, planes)`, the four planes of its block
    /// unmasked; `fb` for any other length.
    fn plane_operand(&mut self, r: &[Reg], fb: Block) -> (Value, Value, Vec<Value>) {
        let (l, rt, d) = (self.ld(r[1]), self.ld(r[2]), self.ld(r[3]));
        let down = self.b.ins().icmp_imm_s(IntCC::Equal, d, 1);
        let hi = self.b.ins().select(down, l, rt);
        let lo = self.b.ins().select(down, rt, l);
        let diff = self.b.ins().isub(hi, lo);
        let ge = self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, hi, lo);
        let small = self.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, diff, 64);
        let okn = self.b.ins().band(ge, small);
        self.guard(okn, fb);
        let n = self.b.ins().iadd_imm_s(diff, 1);
        let two = self.c64(2);
        let sh = self.b.ins().ishl(two, diff);
        let mask = self.b.ins().iadd_imm_s(sh, -1);
        if let Some(o) = self.inplace.iter().find(|o| o.tmp == r[0]).copied() {
            note_site(9);
            return (n, mask, self.in_place_words(&o, fb));
        }
        let a = self.ld(r[0]);
        let p = self.host(a, Some(r[0]), Op::C(0), Op::C(32), false, fb);
        let gf = self.gf;
        let w: Vec<Value> = (0..4)
            .map(|k| self.b.ins().load(I64, gf, p, 8 * k))
            .collect();
        (n, mask, w)
    }

    /// The `u64` division of `ieee::fast_div` for operands of `n` and `k` elements (bits `x`,
    /// `y`): the result's element count and bits.
    #[allow(clippy::too_many_arguments)]
    fn div_core(
        &mut self,
        kind: u8,
        signed: bool,
        n: Value,
        x: Value,
        k: Value,
        y: Value,
        fb: Block,
    ) -> (Value, Value) {
        let (c0, c1) = (self.c64(0), self.c64(1));
        // Magnitude and whether the operand is negative (the most negative value is its own
        // magnitude as an unsigned one).
        let mag = |g: &mut Self, v: Value, n: Value| {
            let nm1 = g.b.ins().isub(n, c1);
            let sh = g.b.ins().ushr(v, nm1);
            let sb = g.b.ins().band(sh, c1);
            let neg = g.b.ins().icmp_imm_s(IntCC::NotEqual, sb, 0);
            let nv = g.b.ins().ineg(v);
            let lm = g.low_mask(n);
            let nv = g.b.ins().band(nv, lm);
            (g.b.ins().select(neg, nv, v), neg)
        };
        let ((xm, xneg), (ym, yneg)) = if signed {
            (mag(self, x, n), mag(self, y, k))
        } else {
            ((x, c0), (y, c0))
        };
        let nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, ym, 0);
        self.guard(nz, fb);
        if kind == 0 {
            let q = self.b.ins().udiv(xm, ym);
            if !signed {
                return (n, q);
            }
            let flip = self.b.ins().bxor(xneg, yneg);
            let nq = self.b.ins().ineg(q);
            return (n, self.b.ins().select(flip, nq, q));
        }
        let r = self.b.ins().urem(xm, ym);
        if !signed {
            return (k, r);
        }
        let nr = self.b.ins().ineg(r);
        let res = if kind == 1 {
            self.b.ins().select(xneg, nr, r)
        } else {
            let rz = self.b.ins().icmp_imm_s(IntCC::NotEqual, r, 0);
            let r_ym = self.b.ins().isub(r, ym);
            let ym_r = self.b.ins().isub(ym, r);
            let both = self.b.ins().band(xneg, yneg);
            let yz = self.b.ins().band(yneg, rz);
            let xz = self.b.ins().band(xneg, rz);
            let t = self.b.ins().select(xz, ym_r, r);
            let t = self.b.ins().select(yz, r_ym, t);
            self.b.ins().select(both, nr, t)
        };
        (k, res)
    }

    /// `ieee::div_wide_int`: the vector (`n` elements, bits `vb`) and an integer `v` that does not
    /// fit it. The result bits; where the body warns, fails or divides by zero the callback runs.
    #[allow(clippy::too_many_arguments)]
    fn div_wide_int(
        &mut self,
        kind: u8,
        signed: bool,
        form: yavs_ir::ieee::Form,
        n: Value,
        vb: Value,
        v: Value,
        fb: Block,
    ) -> Value {
        let c0 = self.c64(0);
        if !signed {
            // A negative `natural` is the native's error.
            let nn = self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, v, c0);
            self.guard(nn, fb);
        }
        let x = if signed { self.sext_bits(vb, n) } else { vb };
        // Floored remainder: the divisor's sign.
        let floor_mod = |g: &mut Self, r: Value, d: Value| {
            let rz = g.b.ins().icmp_imm_s(IntCC::NotEqual, r, 0);
            let xr = g.b.ins().bxor(r, d);
            let opp = g.b.ins().icmp_imm_s(IntCC::SignedLessThan, xr, 0);
            let adj = g.b.ins().band(rz, opp);
            let rd = g.b.ins().iadd(r, d);
            g.b.ins().select(adj, rd, r)
        };
        // The result fits `n` elements, else the body warns.
        let fits_n = |g: &mut Self, r: Value| {
            let ok = if signed {
                let m = g.low_mask(n);
                let t = g.b.ins().band(r, m);
                let e = g.sext_bits(t, n);
                g.b.ins().icmp(IntCC::Equal, e, r)
            } else {
                let m = g.low_mask(n);
                let hi = g.b.ins().band_not(r, m);
                g.b.ins().icmp_imm_s(IntCC::Equal, hi, 0)
            };
            g.guard(ok, fb);
        };
        if form == yavs_ir::ieee::Form::Vi {
            return match (kind, signed) {
                (0, _) => c0,
                (_, false) => vb,
                (1, true) => self.b.ins().srem(x, v),
                _ => {
                    let r = self.b.ins().srem(x, v);
                    let r = floor_mod(self, r, v);
                    fits_n(self, r);
                    r
                }
            };
        }
        // An integer dividend: the vector must not be zero (nor -1, where a signed division
        // overflows for the most negative integer).
        let nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, x, 0);
        self.guard(nz, fb);
        if signed {
            let ok = self.b.ins().icmp_imm_s(IntCC::NotEqual, x, -1);
            self.guard(ok, fb);
        }
        match (kind, signed) {
            // `natural rem unsigned` is a length error in the body.
            (1, false) => {
                let never = self.b.ins().icmp_imm_s(IntCC::Equal, c0, 1);
                self.guard(never, fb);
                c0
            }
            (0, false) => {
                let q = self.b.ins().udiv(v, x);
                fits_n(self, q);
                q
            }
            (0, true) => {
                let q = self.b.ins().sdiv(v, x);
                fits_n(self, q);
                q
            }
            (_, false) => self.b.ins().urem(v, x),
            (1, true) => self.b.ins().srem(v, x),
            _ => {
                let r = self.b.ins().srem(v, x);
                floor_mod(self, r, x)
            }
        }
    }

    /// The low `n` bits (0 to 64) as a mask.
    fn low_mask(&mut self, n: Value) -> Value {
        let full = self.b.ins().icmp_imm_s(IntCC::Equal, n, 64);
        let one = self.c64(1);
        let sh = self.b.ins().ishl(one, n);
        let low = self.b.ins().iadd_imm_s(sh, -1);
        let ones = self.c64(-1);
        self.b.ins().select(full, ones, low)
    }

    /// The value of `bits` of `n` elements as a signed integer.
    fn sext_bits(&mut self, x: Value, n: Value) -> Value {
        let sixty4 = self.c64(64);
        let k = self.b.ins().isub(sixty4, n);
        let up = self.b.ins().ishl(x, k);
        self.b.ins().sshr(up, k)
    }

    /// Planes 0 and 1 of gate `op` of two blocks (`y` unused for `Not`): the gate of the bits
    /// where every element under `mask` is `0 1 L H`, else the std_logic_1164 tables
    /// (`logic_block`) out of line.
    fn gate_planes(
        &mut self,
        op: yavs_ir::LOp,
        x: [Value; 4],
        y: [Value; 4],
        mask: Value,
    ) -> [Value; 2] {
        use yavs_ir::LOp;
        note_site(5);
        let lx = self.b.ins().band_not(x[1], x[3]);
        let live = if op == LOp::Not {
            lx
        } else {
            let ly = self.b.ins().band_not(y[1], y[3]);
            self.b.ins().band(lx, ly)
        };
        let bad = self.b.ins().band_not(mask, live);
        let clean = self.b.ins().icmp_imm_s(IntCC::Equal, bad, 0);
        let (bits, meta, join) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.set_cold_block(meta);
        let p0 = self.b.append_block_param(join, I64);
        let p1 = self.b.append_block_param(join, I64);
        self.brif_split(clean, bits, meta);
        self.b.switch_to_block(bits);
        let (a, b) = (x[0], y[0]);
        let r = match op {
            LOp::And => self.b.ins().band(a, b),
            LOp::Nand => {
                let t = self.b.ins().band(a, b);
                self.b.ins().bnot(t)
            }
            LOp::Or => self.b.ins().bor(a, b),
            LOp::Nor => {
                let t = self.b.ins().bor(a, b);
                self.b.ins().bnot(t)
            }
            LOp::Xor => self.b.ins().bxor(a, b),
            LOp::Xnor => {
                let t = self.b.ins().bxor(a, b);
                self.b.ins().bnot(t)
            }
            _ => self.b.ins().bnot(a),
        };
        let ones = self.c64(-1);
        self.b
            .ins()
            .jump(join, &[BlockArg::Value(r), BlockArg::Value(ones)]);
        self.b.switch_to_block(meta);
        let [m0, m1] = self.logic_block(op, x, y);
        self.b
            .ins()
            .jump(join, &[BlockArg::Value(m0), BlockArg::Value(m1)]);
        self.b.switch_to_block(join);
        [p0, p1]
    }

    /// The code of reduction `g` over blocks of planes, each with the mask of its elements, as
    /// the native: a deciding `0`/`L` (`and`) or `1`/`H` (`or`), else `U` if any is `U`, `X` if
    /// any other is not `0 1 L H`, else the gate of the bits.
    fn reduce_code(&mut self, g: yavs_ir::ieee::Gate, blocks: &[([Value; 4], Value)]) -> Value {
        use yavs_ir::ieee::Gate;
        let or = |g: &mut Self, a: Option<Value>, b: Value| match a {
            Some(a) => g.b.ins().bor(a, b),
            None => b,
        };
        let (mut ones, mut zeros, mut un, mut other, mut count) = (None, None, None, None, None);
        for &(p, mask) in blocks {
            let live = self.b.ins().band_not(p[1], p[3]);
            let live = self.b.ins().band(live, mask);
            let o = self.b.ins().band(live, p[0]);
            let z = self.b.ins().band_not(live, p[0]);
            let a01 = self.b.ins().bor(p[0], p[1]);
            let a23 = self.b.ins().bor(p[2], p[3]);
            let any = self.b.ins().bor(a01, a23);
            let u = self.b.ins().band_not(mask, any);
            let known = self.b.ins().bor(live, u);
            let x = self.b.ins().band_not(mask, known);
            if matches!(g, Gate::Xor | Gate::Xnor) {
                let c = self.b.ins().popcnt(o);
                count = Some(match count {
                    Some(t) => self.b.ins().iadd(t, c),
                    None => c,
                });
            }
            ones = Some(or(self, ones, o));
            zeros = Some(or(self, zeros, z));
            un = Some(or(self, un, u));
            other = Some(or(self, other, x));
        }
        let (Some(ones), Some(zeros), Some(un), Some(other)) = (ones, zeros, un, other) else {
            unreachable!("a reduction of no block")
        };
        let notu = self.b.ins().icmp_imm_s(IntCC::Equal, un, 0);
        let meta = self.b.ins().uextend(I64, notu);
        let bad = self.b.ins().bor(un, other);
        let is_meta = self.b.ins().icmp_imm_s(IntCC::NotEqual, bad, 0);
        let r = match g {
            Gate::And | Gate::Nand | Gate::Or | Gate::Nor => {
                let and = matches!(g, Gate::And | Gate::Nand);
                let decide = if and { zeros } else { ones };
                let hit = self.b.ins().icmp_imm_s(IntCC::NotEqual, decide, 0);
                let (on_hit, plain) = if and { (2, 3) } else { (3, 2) };
                let plain = self.c64(plain);
                let rest = self.b.ins().select(is_meta, meta, plain);
                let on_hit = self.c64(on_hit);
                self.b.ins().select(hit, on_hit, rest)
            }
            Gate::Xor | Gate::Xnor => {
                let n1 = count.unwrap_or(ones);
                let par = self.b.ins().band_imm_s(n1, 1);
                let bit = self.b.ins().iadd_imm_s(par, 2);
                self.b.ins().select(is_meta, meta, bit)
            }
        };
        // `not` swaps `0` and `1` and keeps `U` and `X`.
        if matches!(g, Gate::Nand | Gate::Nor | Gate::Xnor) {
            let ge2 = self
                .b
                .ins()
                .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, r, 2);
            let flip = self.b.ins().bxor_imm_s(r, 1);
            self.b.ins().select(ge2, flip, r)
        } else {
            r
        }
    }

    /// `is_x` over blocks of planes with their masks: any element not `0 1 L H` (plane 1 set,
    /// plane 3 clear).
    fn is_x_code(&mut self, blocks: &[([Value; 4], Value)]) -> Value {
        let mut bad = None;
        for &(p, mask) in blocks {
            let live = self.b.ins().band_not(p[1], p[3]);
            let b = self.b.ins().band_not(mask, live);
            bad = Some(match bad {
                Some(a) => self.b.ins().bor(a, b),
                None => b,
            });
        }
        let bad = bad.unwrap_or_else(|| self.c64(0));
        let r = self.b.ins().icmp_imm_s(IntCC::NotEqual, bad, 0);
        self.b.ins().uextend(I64, r)
    }

    /// The element count of an array operand (`data, left, right, dir`) whose bounds are
    /// constants here.
    fn known_len(&self, r: &[Reg]) -> Option<u64> {
        let (l, rt, d) = (self.kint(r[1])?, self.kint(r[2])?, self.kint(r[3])?);
        let (hi, lo) = if d == 1 { (l, rt) } else { (rt, l) };
        u64::try_from(hi.checked_sub(lo)?.checked_add(1)?).ok()
    }

    /// The lengths of the array operands of `op` when `ieee_wide` takes it: all known here, of
    /// at most 128 elements (two blocks), and some operand or the result over 64.
    fn wide_lens(&self, op: yavs_ir::ieee::Op, layout: &[Arg], rs: &[Reg]) -> Option<Vec<u64>> {
        use yavs_ir::ieee::{ARRAY_REGS, Form, Op};
        let mut lens = Vec::new();
        let mut at = 0;
        for a in layout {
            if *a == Arg::Arr {
                lens.push(self.known_len(rs.get(at..at + ARRAY_REGS)?)?);
                at += ARRAY_REGS;
            } else {
                at += 1;
            }
        }
        let wide = |n: u64| (65..=128).contains(&n);
        let ok = match (op, lens.as_slice()) {
            (Op::IsX(true) | Op::Reduce(_) | Op::VecNot | Op::NumNot, &[n]) => wide(n),
            (Op::VecGate(_) | Op::NumGate(_), &[n, k]) => wide(n) && n == k,
            (Op::Add { .. }, &[n]) => wide(n),
            (Op::Add { .. }, &[n, k]) => (1..=128).contains(&n.min(k)) && wide(n.max(k)),
            (Op::Mul { form: Form::Vv, .. }, &[n, k]) => {
                n.max(k) <= 128 && n.min(k) >= 1 && (65..=192).contains(&(n + k))
            }
            _ => false,
        };
        ok.then_some(lens)
    }

    /// The blocks of planes of an array operand of `n` (1 to 128, known) elements, with the mask
    /// of the elements of each.
    fn wide_blocks(&mut self, r: &[Reg], n: u64, fb: Block) -> Vec<([Value; 4], Value)> {
        let nb = n.div_ceil(64);
        let a = self.ld(r[0]);
        let p = self.host(a, Some(r[0]), Op::C(0), Op::C(32 * nb), false, fb);
        let gf = self.gf;
        (0..nb)
            .map(|k| {
                let w = std::array::from_fn(|j| {
                    self.b
                        .ins()
                        .load(I64, gf, p, (32 * k + 8 * j as u64) as i32)
                });
                (w, self.c64(low_bits(n - 64 * k) as i64))
            })
            .collect()
    }

    /// The bits of blocks of `0 1 L H` (and, with `pure`, no `L` or `H`), taking `fb` for any
    /// other element value.
    fn clean_bits(&mut self, blocks: &[([Value; 4], Value)], pure: bool, fb: Block) -> Vec<Value> {
        let mut ok = None;
        let mut bits = Vec::new();
        for &(w, mask) in blocks {
            let live = self.b.ins().band_not(w[1], w[3]);
            let zero = self.b.ins().band_not(live, w[0]);
            let one = self.b.ins().band(live, w[0]);
            let both = self.b.ins().bor(zero, one);
            let all = self.b.ins().band(both, mask);
            let mut good = self.b.ins().icmp(IntCC::Equal, all, mask);
            if pure {
                let weak = self.b.ins().band(w[2], mask);
                let okw = self.b.ins().icmp_imm_s(IntCC::Equal, weak, 0);
                good = self.b.ins().band(good, okw);
            }
            ok = Some(match ok {
                Some(o) => self.b.ins().band(o, good),
                None => good,
            });
            bits.push(self.b.ins().band(one, mask));
        }
        if let Some(ok) = ok {
            self.guard(ok, fb);
        }
        bits
    }

    /// The bits of an operand of `n` elements (one word per block) extended to `words` words
    /// with zeros or, `signed`, its sign.
    fn ext_words(&mut self, bits: &[Value], n: u64, signed: bool, words: usize) -> Vec<Value> {
        let mut w = bits.to_vec();
        let top = w.len() - 1;
        let k = n - 64 * top as u64;
        if signed && k < 64 {
            let up = self.b.ins().ishl_imm_s(w[top], (64 - k) as i64);
            w[top] = self.b.ins().sshr_imm_s(up, (64 - k) as i64);
        }
        let fill = if signed {
            self.b.ins().sshr_imm_s(w[top], 63)
        } else {
            self.c64(0)
        };
        w.resize(words, fill);
        w
    }

    /// `ieee_native` of an op `wide_lens` takes: its operands of up to two blocks, the result of
    /// up to three, the same values as the native's (the clean cases of the arithmetic; every
    /// element value for the gates, `is_x` and the reductions).
    fn ieee_wide(
        &mut self,
        op: yavs_ir::ieee::Op,
        layout: &[Arg],
        rs: &[Reg],
        lens: &[u64],
        fb: Block,
    ) -> Out {
        use yavs_ir::ieee::{ARRAY_REGS, Form, Op};
        note_site(4);
        let (mut arrs, mut ints) = (Vec::new(), Vec::new());
        let mut at = 0;
        for a in layout {
            if *a == Arg::Arr {
                let n = lens[arrs.len()];
                arrs.push(self.wide_blocks(&rs[at..at + ARRAY_REGS], n, fb));
                at += ARRAY_REGS;
            } else {
                ints.push(self.ld(rs[at]));
                at += 1;
            }
        }
        let ones = self.c64(-1);
        match op {
            Op::IsX(true) => Out::Scalar(self.is_x_code(&arrs[0])),
            Op::Reduce(g) => Out::Scalar(self.reduce_code(g, &arrs[0])),
            Op::VecGate(g) | Op::NumGate(g) => {
                let r = (0..arrs[0].len())
                    .map(|k| self.logic_block(gate_lop(g), arrs[0][k].0, arrs[1][k].0))
                    .collect();
                let n = self.c64(lens[0] as i64);
                Out::Planes(n, r, matches!(op, Op::VecGate(_)))
            }
            Op::VecNot | Op::NumNot => {
                let r = arrs[0]
                    .iter()
                    .map(|&(x, _)| self.logic_block(yavs_ir::LOp::Not, x, x))
                    .collect();
                let n = self.c64(lens[0] as i64);
                Out::Planes(n, r, op == Op::VecNot)
            }
            Op::Add { sub, signed, form } => {
                let (x, y, n) = if form == Form::Vv {
                    let (a, b) = (
                        self.clean_bits(&arrs[0], false, fb),
                        self.clean_bits(&arrs[1], false, fb),
                    );
                    (
                        self.ext_words(&a, lens[0], signed, 2),
                        self.ext_words(&b, lens[1], signed, 2),
                        lens[0].max(lens[1]),
                    )
                } else {
                    // An integer of a vector of at least 64 elements always fits it; a `natural`
                    // must not be negative.
                    let v = ints[0];
                    if !signed {
                        let c0 = self.c64(0);
                        let nn = self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, v, c0);
                        self.guard(nn, fb);
                    }
                    let a = self.clean_bits(&arrs[0], false, fb);
                    let vw = self.ext_words(&[v], 64, signed, 2);
                    let a = self.ext_words(&a, lens[0], signed, 2);
                    if form == Form::Vi {
                        (a, vw, lens[0])
                    } else {
                        (vw, a, lens[0])
                    }
                };
                let (lo, hi) = if sub {
                    let lo = self.b.ins().isub(x[0], y[0]);
                    let borrow = self.b.ins().icmp(IntCC::UnsignedLessThan, x[0], y[0]);
                    let borrow = self.b.ins().uextend(I64, borrow);
                    let hi = self.b.ins().isub(x[1], y[1]);
                    (lo, self.b.ins().isub(hi, borrow))
                } else {
                    let lo = self.b.ins().iadd(x[0], y[0]);
                    let carry = self.b.ins().icmp(IntCC::UnsignedLessThan, lo, x[0]);
                    let carry = self.b.ins().uextend(I64, carry);
                    let hi = self.b.ins().iadd(x[1], y[1]);
                    (lo, self.b.ins().iadd(hi, carry))
                };
                let n = self.c64(n as i64);
                Out::Planes(n, vec![[lo, ones], [hi, ones]], false)
            }
            // The product modulo 2 to the 192 of the operands extended to three words, from
            // the 64-bit products of their words.
            Op::Mul { signed, .. } => {
                let (a, b) = (
                    self.clean_bits(&arrs[0], false, fb),
                    self.clean_bits(&arrs[1], false, fb),
                );
                let x = self.ext_words(&a, lens[0], signed, 3);
                let y = self.ext_words(&b, lens[1], signed, 3);
                let n = lens[0] + lens[1];
                let w0 = self.b.ins().imul(x[0], y[0]);
                let h00 = self.b.ins().umulhi(x[0], y[0]);
                let l01 = self.b.ins().imul(x[0], y[1]);
                let l10 = self.b.ins().imul(x[1], y[0]);
                let s1 = self.b.ins().iadd(h00, l01);
                let w1 = self.b.ins().iadd(s1, l10);
                let mut r = vec![[w0, ones], [w1, ones]];
                if n > 128 {
                    let c1 = self.b.ins().icmp(IntCC::UnsignedLessThan, s1, h00);
                    let c2 = self.b.ins().icmp(IntCC::UnsignedLessThan, w1, s1);
                    let c1 = self.b.ins().uextend(I64, c1);
                    let c2 = self.b.ins().uextend(I64, c2);
                    let h01 = self.b.ins().umulhi(x[0], y[1]);
                    let h10 = self.b.ins().umulhi(x[1], y[0]);
                    let l11 = self.b.ins().imul(x[1], y[1]);
                    let l20 = self.b.ins().imul(x[2], y[0]);
                    let l02 = self.b.ins().imul(x[0], y[2]);
                    let mut w2 = self.b.ins().iadd(h01, h10);
                    for t in [c1, c2, l11, l20, l02] {
                        w2 = self.b.ins().iadd(w2, t);
                    }
                    r.push([w2, ones]);
                }
                let n = self.c64(n as i64);
                Out::Planes(n, r, false)
            }
            _ => unreachable!("`wide_lens` takes no {op:?}"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ieee_native(
        &mut self,
        pc: u32,
        inst: &Inst,
        f: &Func,
        op: yavs_ir::ieee::Op,
        native: yavs_ir::NativeId,
        args: yavs_ir::Regs,
        dst: Option<Reg>,
    ) -> Result<(), String> {
        use yavs_ir::ieee::{ARRAY_REGS, Cmp, Form, Op, Opd, Shift, Syn, SynKind};
        let rs = ok(f.regs(args), "operand list out of range")?.to_vec();
        let d = ok(dst, "a native without a result")?;
        let layout = ok(ieee_layout(op), "not a native computed in place")?;
        // The native call is the rare way (wide operands, metavalues): out of line.
        let (fb, done) = (self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(fb);
        // An operand read in place must be an array operand of the small path.
        let mut data = Vec::new();
        let mut at = 0;
        for a in layout {
            if *a == Arg::Arr {
                data.push(rs[at]);
                at += ARRAY_REGS;
            } else {
                at += 1;
            }
        }
        let wide = self.wide_lens(op, layout, &rs);
        if wide.is_some() || self.inplace.iter().any(|o| !data.contains(&o.tmp)) {
            let ops = std::mem::take(&mut self.inplace);
            self.make_temps(f, &ops);
        }
        if let Some(lens) = wide {
            let out = self.ieee_wide(op, layout, &rs, &lens, fb);
            return self.ieee_put(pc, inst, f, native, args, d, out, fb, done);
        }
        let pure = matches!(
            op,
            Op::Resize { .. }
                | Op::Shift(_)
                | Op::ShiftFn(_)
                | Op::Div { .. }
                | Op::Syn(Syn::Shift { .. })
                | Op::Syn(Syn::Unary { neg: false, .. } | Syn::Unary { abs: true, .. })
        );
        // `std_match`, `?=` / `?/=`, `is_x`, the reductions and the gates take every element
        // value: all four planes.
        let plane_op = matches!(
            op,
            Op::Match
                | Op::IsX(true)
                | Op::Reduce(_)
                | Op::VecGate(_)
                | Op::NumGate(_)
                | Op::VecNot
                | Op::NumNot
                | Op::MatchEq { .. }
                | Op::QCompare {
                    cmp: Cmp::Eq | Cmp::Ne,
                    ..
                }
        );
        let (mut arrs, mut ints, mut planes) = (Vec::new(), Vec::new(), Vec::new());
        let mut at = 0;
        for a in layout {
            match a {
                Arg::Arr if plane_op => {
                    let (n, mask, w) = self.plane_operand(&rs[at..at + ARRAY_REGS], fb);
                    arrs.push((n, w[0], mask));
                    planes.push(w);
                    at += ARRAY_REGS;
                }
                Arg::Arr => {
                    arrs.push(self.small_operand(&rs[at..at + ARRAY_REGS], pure, fb));
                    at += ARRAY_REGS;
                }
                Arg::Int => {
                    ints.push(self.ld(rs[at]));
                    at += 1;
                }
            }
        }
        let c0 = self.c64(0);
        let c1 = self.c64(1);
        // `natural`: a negative integer is the native's error.
        let nonneg =
            |g: &mut Self, x: Value| g.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, x, c0);
        // Unsigned or signed `size` low bits hold `v` (the native warns when they do not).
        let fits = |g: &mut Self, v: Value, n: Value, mask: Value, signed: bool| {
            if signed {
                let m = g.b.ins().band(v, mask);
                let e = g.sext_bits(m, n);
                g.b.ins().icmp(IntCC::Equal, e, v)
            } else {
                let nn = nonneg(g, v);
                let hi = g.b.ins().band_not(v, mask);
                let z = g.b.ins().icmp_imm_s(IntCC::Equal, hi, 0);
                g.b.ins().band(nn, z)
            }
        };
        let out = match op {
            Op::ToInteger { signed } => {
                let (n, bits, mask) = arrs[0];
                let nm1 = self.b.ins().isub(n, c1);
                let sh = self.b.ins().ushr(bits, nm1);
                let top = self.b.ins().band(sh, c1);
                let neg = if signed {
                    self.b.ins().icmp_imm_s(IntCC::NotEqual, top, 0)
                } else {
                    self.b.ins().icmp(IntCC::NotEqual, c0, c0)
                };
                if signed {
                    // `to_signed (1, 1)` truncates: the native words that warning.
                    let one_el = self.b.ins().icmp_imm_s(IntCC::Equal, n, 1);
                    let bad = self.b.ins().band(one_el, neg);
                    let okb = self.b.ins().bxor_imm_s(bad, 1);
                    self.guard(okb, fb);
                }
                let nb = self.b.ins().band_not(mask, bits);
                let mag = self.b.ins().select(neg, nb, bits);
                // Beyond `integer'high` of the shortest revision the native decides.
                let okm = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, mag, 0x7fff_ffff);
                self.guard(okm, fb);
                let nm = self.b.ins().bnot(mag);
                Out::Scalar(self.b.ins().select(neg, nm, mag))
            }
            Op::Add { signed, form, .. } | Op::MinMax { signed, form, .. } => {
                let (n, x, y) = match form {
                    Form::Vv => {
                        let ((n1, b1, _), (n2, b2, _)) = (arrs[0], arrs[1]);
                        let n = self.b.ins().umax(n1, n2);
                        let mask = self.low_mask(n);
                        let ext = |g: &mut Self, bits: Value, k: Value| {
                            if signed {
                                let e = g.sext_bits(bits, k);
                                g.b.ins().band(e, mask)
                            } else {
                                bits
                            }
                        };
                        (n, ext(self, b1, n1), ext(self, b2, n2))
                    }
                    _ => {
                        let (n, bits, mask) = arrs[0];
                        let v = ints[0];
                        let okf = fits(self, v, n, mask, signed);
                        self.guard(okf, fb);
                        let iv = self.b.ins().band(v, mask);
                        if form == Form::Vi {
                            (n, bits, iv)
                        } else {
                            (n, iv, bits)
                        }
                    }
                };
                let r = match op {
                    Op::Add { sub: true, .. } => self.b.ins().isub(x, y),
                    Op::Add { .. } => self.b.ins().iadd(x, y),
                    // The larger or smaller of the extended values.
                    Op::MinMax { max, .. } => {
                        let less = if signed {
                            let (sx, sy) = (self.sext_bits(x, n), self.sext_bits(y, n));
                            self.b.ins().icmp(IntCC::SignedLessThan, sx, sy)
                        } else {
                            self.b.ins().icmp(IntCC::UnsignedLessThan, x, y)
                        };
                        if max {
                            self.b.ins().select(less, y, x)
                        } else {
                            self.b.ins().select(less, x, y)
                        }
                    }
                    _ => return Err("not a native computed in place".into()),
                };
                Out::Vector(n, r, false)
            }
            // `l + r` elements: the low bits of the product of the operands extended to 64. An
            // integer is `to_unsigned`/`to_signed` at the vector's length, so `2 n` elements.
            Op::Mul { signed, form } => {
                let ((n1, b1), (n2, b2)) = match form {
                    Form::Vv => ((arrs[0].0, arrs[0].1), (arrs[1].0, arrs[1].1)),
                    _ => {
                        let (n, bits, mask) = arrs[0];
                        let v = ints[0];
                        let okf = fits(self, v, n, mask, signed);
                        self.guard(okf, fb);
                        let iv = self.b.ins().band(v, mask);
                        if form == Form::Vi {
                            ((n, bits), (n, iv))
                        } else {
                            ((n, iv), (n, bits))
                        }
                    }
                };
                let n = self.b.ins().iadd(n1, n2);
                let fit = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, n, 64);
                self.guard(fit, fb);
                let (x, y) = if signed {
                    (self.sext_bits(b1, n1), self.sext_bits(b2, n2))
                } else {
                    (b1, b2)
                };
                Out::Vector(n, self.b.ins().imul(x, y), false)
            }
            // `?=` / `?/=` of operands of one length, any element value: the body's fold as
            // `U` (a `U` not against `-`), else `X`, else a mismatch (`'0'`, `'1'` for `?/=`);
            // the predefined ones (`MatchEq`) AND the matches: a mismatch, else `U`, else `X`.
            Op::QCompare {
                cmp: Cmp::Eq | Cmp::Ne,
                ..
            }
            | Op::MatchEq { vec: true, .. } => {
                let (k, signed, form, and) = match op {
                    Op::QCompare { cmp, signed, form } => (cmp, signed, form, false),
                    Op::MatchEq { ne, .. } => {
                        (if ne { Cmp::Ne } else { Cmp::Eq }, false, Form::Vv, true)
                    }
                    _ => return Err("not a native computed in place".into()),
                };
                let (n, _, mask) = arrs[0];
                let (p, q) = match form {
                    Form::Vv => {
                        let same = self.b.ins().icmp(IntCC::Equal, n, arrs[1].0);
                        self.guard(same, fb);
                        (planes[0].clone(), planes[1].clone())
                    }
                    _ => {
                        let v = ints[0];
                        let okf = fits(self, v, n, mask, signed);
                        self.guard(okf, fb);
                        let iv = self.b.ins().band(v, mask);
                        (planes[0].clone(), vec![iv, mask, c0, c0])
                    }
                };
                let dash = self.b.ins().bor(p[3], q[3]);
                let live = self.b.ins().band_not(mask, dash);
                let unk = |g: &mut Self, x: &[Value]| {
                    let a = g.b.ins().bor(x[0], x[1]);
                    let b = g.b.ins().bor(x[2], x[3]);
                    let o = g.b.ins().bor(a, b);
                    g.b.ins().bnot(o)
                };
                let (up, uq) = (unk(self, &p), unk(self, &q));
                let u = self.b.ins().bor(up, uq);
                let dp = self.b.ins().band_not(p[1], p[3]);
                let dq = self.b.ins().band_not(q[1], q[3]);
                let both = self.b.ins().band(dp, dq);
                let un = self.b.ins().band(live, u);
                let nu = self.b.ins().band_not(live, u);
                let xx = self.b.ins().band_not(nu, both);
                let diff = self.b.ins().bxor(p[0], q[0]);
                let lb = self.b.ins().band(live, both);
                let mis = self.b.ins().band(lb, diff);
                let (m_val, e_val) = if k == Cmp::Ne { (3, 2) } else { (2, 3) };
                let (cm, ce, cx) = (self.c64(m_val), self.c64(e_val), self.c64(1));
                let tm = self.b.ins().icmp_imm_s(IntCC::NotEqual, mis, 0);
                let tx = self.b.ins().icmp_imm_s(IntCC::NotEqual, xx, 0);
                let tu = self.b.ins().icmp_imm_s(IntCC::NotEqual, un, 0);
                Out::Scalar(if and {
                    let r = self.b.ins().select(tx, cx, ce);
                    let r = self.b.ins().select(tu, c0, r);
                    self.b.ins().select(tm, cm, r)
                } else {
                    let r = self.b.ins().select(tm, cm, ce);
                    let r = self.b.ins().select(tx, cx, r);
                    self.b.ins().select(tu, c0, r)
                })
            }
            // `ieee::fast_div`: the magnitudes divided, the signs applied as the bodies do. A zero
            // divisor goes to the callback, which hands the call to the body. An integer wider than
            // the vector is `div_wide_int`; where the body warns, or fails, the callback runs.
            Op::Div { kind, signed, form } => {
                if form == Form::Vv {
                    let (len, bits) =
                        self.div_core(kind, signed, arrs[0].0, arrs[0].1, arrs[1].0, arrs[1].1, fb);
                    Out::Vector(len, bits, false)
                } else {
                    let (n, vb, mask) = arrs[0];
                    let v = ints[0];
                    let fit = fits(self, v, n, mask, signed);
                    let (fit_b, wide_b, join) = (
                        self.b.create_block(),
                        self.b.create_block(),
                        self.b.create_block(),
                    );
                    let res = self.b.append_block_param(join, I64);
                    self.brif_split(fit, fit_b, wide_b);
                    self.b.switch_to_block(fit_b);
                    let iv = self.b.ins().band(v, mask);
                    let (x, y) = if form == Form::Vi { (vb, iv) } else { (iv, vb) };
                    let (_, bits) = self.div_core(kind, signed, n, x, n, y, fb);
                    self.b.ins().jump(join, &[BlockArg::Value(bits)]);
                    self.b.switch_to_block(wide_b);
                    let bits = self.div_wide_int(kind, signed, form, n, vb, v, fb);
                    self.b.ins().jump(join, &[BlockArg::Value(bits)]);
                    self.b.switch_to_block(join);
                    Out::Vector(n, res, false)
                }
            }
            Op::Compare {
                cmp: k,
                signed,
                form,
            }
            | Op::QCompare {
                cmp: k,
                signed,
                form,
            } => {
                // `?=` ...: `'0'` or `'1'`, and an integer must fit the vector's length.
                let q = matches!(op, Op::QCompare { .. });
                let (x, y) = match form {
                    Form::Vv => {
                        let ((n1, b1, _), (n2, b2, _)) = (arrs[0], arrs[1]);
                        if signed {
                            (self.sext_bits(b1, n1), self.sext_bits(b2, n2))
                        } else {
                            (b1, b2)
                        }
                    }
                    _ => {
                        let (n, bits, _) = arrs[0];
                        let v = ints[0];
                        if q {
                            let (n, _, mask) = arrs[0];
                            let okf = fits(self, v, n, mask, signed);
                            self.guard(okf, fb);
                        } else if !signed {
                            let nn = nonneg(self, v);
                            self.guard(nn, fb);
                        }
                        let e = if signed {
                            self.sext_bits(bits, n)
                        } else {
                            bits
                        };
                        if form == Form::Vi { (e, v) } else { (v, e) }
                    }
                };
                let r = self.b.ins().icmp(int_cc(k, signed), x, y);
                let r = self.b.ins().uextend(I64, r);
                Out::Scalar(if q { self.b.ins().iadd_imm_s(r, 2) } else { r })
            }
            // Per element: either side `-`, or both known (`0 1 L H`) with the same value.
            Op::Match => {
                let ((n1, _, mask), (n2, _, _)) = (arrs[0], arrs[1]);
                let same = self.b.ins().icmp(IntCC::Equal, n1, n2);
                self.guard(same, fb);
                let (p, q) = (&planes[0], &planes[1]);
                let kp = self.b.ins().band_not(p[1], p[3]);
                let kq = self.b.ins().band_not(q[1], q[3]);
                let both = self.b.ins().band(kp, kq);
                let diff = self.b.ins().bxor(p[0], q[0]);
                let eq = self.b.ins().band_not(both, diff);
                let dash = self.b.ins().bor(p[3], q[3]);
                let ok = self.b.ins().bor(dash, eq);
                let bad = self.b.ins().band_not(mask, ok);
                let r = self.b.ins().icmp_imm_s(IntCC::Equal, bad, 0);
                Out::Scalar(self.b.ins().uextend(I64, r))
            }
            Op::ToUnsigned | Op::ToSigned => {
                let signed = op == Op::ToSigned;
                let (v, size) = (ints[0], ints[1]);
                let ge = self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, size, c1);
                let le = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::SignedLessThanOrEqual, size, 64);
                let okr = self.b.ins().band(ge, le);
                self.guard(okr, fb);
                let mask = self.low_mask(size);
                let okf = fits(self, v, size, mask, signed);
                self.guard(okf, fb);
                let bits = self.b.ins().band(v, mask);
                Out::Vector(size, bits, false)
            }
            Op::Resize { signed } => {
                let (n, bits, _) = arrs[0];
                let new = ints[0];
                let ge = self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, new, c1);
                let le = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::SignedLessThanOrEqual, new, 64);
                let okr = self.b.ins().band(ge, le);
                self.guard(okr, fb);
                let res = if signed {
                    let m = self.b.ins().umin(n, new);
                    let keep = self.b.ins().isub(m, c1);
                    let nm1 = self.b.ins().isub(n, c1);
                    let sh = self.b.ins().ushr(bits, nm1);
                    let sb = self.b.ins().band(sh, c1);
                    let sign = self.b.ins().icmp_imm_s(IntCC::NotEqual, sb, 0);
                    let lk = self.low_mask(keep);
                    let kept = self.b.ins().band(bits, lk);
                    let ln = self.low_mask(new);
                    let ext = self.b.ins().band_not(ln, lk);
                    let pickext = self.b.ins().select(sign, ext, c0);
                    self.b.ins().bor(kept, pickext)
                } else {
                    let m = self.b.ins().umin(n, new);
                    let lm = self.low_mask(m);
                    self.b.ins().band(bits, lm)
                };
                Out::Vector(new, res, false)
            }
            Op::Shift(k) | Op::ShiftFn(k) => {
                let (n, bits, mask) = arrs[0];
                let count = ints[0];
                let nn = nonneg(self, count);
                self.guard(nn, fb);
                let big = self
                    .b
                    .ins()
                    .icmp(IntCC::UnsignedGreaterThanOrEqual, count, n);
                let cnt = self.b.ins().select(big, c0, count);
                let res = match k {
                    Shift::Sll => {
                        let r = self.b.ins().ishl(bits, cnt);
                        self.b.ins().select(big, c0, r)
                    }
                    Shift::Srl => {
                        let r = self.b.ins().ushr(bits, cnt);
                        self.b.ins().select(big, c0, r)
                    }
                    Shift::Sra => {
                        // For 0 or 1 elements and a zero count the native keeps the argument's
                        // own bounds.
                        let gt = self.b.ins().icmp(IntCC::UnsignedGreaterThan, n, c1);
                        let nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, count, 0);
                        let okb = self.b.ins().band(gt, nz);
                        self.guard(okb, fb);
                        let nm1 = self.b.ins().isub(n, c1);
                        let kk = self.b.ins().umin(count, nm1);
                        let se = self.sext_bits(bits, n);
                        let r = self.b.ins().sshr(se, kk);
                        self.b.ins().band(r, mask)
                    }
                    // A rotation by `count mod n`; by zero both shifts are by zero.
                    Shift::Rol | Shift::Ror => {
                        let kk = self.b.ins().urem(count, n);
                        let zero = self.b.ins().icmp_imm_s(IntCC::Equal, kk, 0);
                        let nmk = self.b.ins().isub(n, kk);
                        let inv = self.b.ins().select(zero, c0, nmk);
                        let (first, second) = if k == Shift::Rol {
                            (kk, inv)
                        } else {
                            (inv, kk)
                        };
                        let l = self.b.ins().ishl(bits, first);
                        let r = self.b.ins().ushr(bits, second);
                        self.b.ins().bor(l, r)
                    }
                };
                Out::Vector(n, res, false)
            }
            // The operators of the Synopsys packages: both operands extended to the body's
            // common length (an integer: the low bits of its two's complement, so no fit
            // guard), then the plain operation.
            // `conv_unsigned` and friends of a vector: the low `size` bits of the operand
            // extended with zeros or its sign (unlike `resize`, a signed one keeps no sign bit
            // when it shrinks), the weak elements made binary.
            Op::Syn(Syn::Conv {
                from_signed: Some(signed),
                ..
            }) => {
                let (n, bits, _) = arrs[0];
                let new = ints[0];
                let ge = self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, new, c1);
                let le = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::SignedLessThanOrEqual, new, 64);
                let okr = self.b.ins().band(ge, le);
                self.guard(okr, fb);
                let x = if signed {
                    self.sext_bits(bits, n)
                } else {
                    bits
                };
                let mask = self.low_mask(new);
                Out::Vector(new, self.b.ins().band(x, mask), false)
            }
            // `conv_unsigned`, `conv_signed`, `conv_std_logic_vector` of an integer: the low bits
            // of its two's complement. The unsigned body fails for `INTEGER'LOW`.
            Op::Syn(Syn::Conv {
                to_signed,
                from_signed: None,
            }) => {
                let (v, size) = (ints[0], ints[1]);
                let ge = self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, size, c1);
                let le = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::SignedLessThanOrEqual, size, 64);
                let okr = self.b.ins().band(ge, le);
                self.guard(okr, fb);
                if !to_signed {
                    for low in [i64::from(i32::MIN), i64::MIN] {
                        let ne = self.b.ins().icmp_imm_s(IntCC::NotEqual, v, low);
                        self.guard(ne, fb);
                    }
                }
                let mask = self.low_mask(size);
                Out::Vector(size, self.b.ins().band(v, mask), false)
            }
            // `shl` / `shr` of the Synopsys packages: the argument's elements (no weak ones)
            // moved, zeros or the sign shifted in, by a count of at most 31 elements.
            Op::Syn(Syn::Shift { right, signed }) => {
                let ((n, bits, _), (n2, count, _)) = (arrs[0], arrs[1]);
                let lim = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, n2, 31);
                self.guard(lim, fb);
                let big = self
                    .b
                    .ins()
                    .icmp(IntCC::UnsignedGreaterThanOrEqual, count, n);
                let cnt = self.b.ins().select(big, c0, count);
                let res = if !right {
                    let r = self.b.ins().ishl(bits, cnt);
                    self.b.ins().select(big, c0, r)
                } else if !signed {
                    let r = self.b.ins().ushr(bits, cnt);
                    self.b.ins().select(big, c0, r)
                } else {
                    let nm1 = self.b.ins().isub(n, c1);
                    let kk = self.b.ins().umin(count, nm1);
                    let se = self.sext_bits(bits, n);
                    self.b.ins().sshr(se, kk)
                };
                Out::Vector(n, res, false)
            }
            // `conv_integer`: at most 31 (unsigned) or 32 (signed) elements.
            Op::Syn(Syn::ToInt { signed }) => {
                let (n, bits, _) = arrs[0];
                let lim = self.b.ins().icmp_imm_s(
                    IntCC::UnsignedLessThanOrEqual,
                    n,
                    31 + i64::from(signed),
                );
                self.guard(lim, fb);
                Out::Scalar(if signed {
                    self.sext_bits(bits, n)
                } else {
                    bits
                })
            }
            Op::Syn(Syn::Oper { kind, l, r, keep }) => {
                if l.is_vec() && r.is_vec() {
                    let ((n1, b1, _), (n2, b2, _)) = (arrs[0], arrs[1]);
                    let p = if l == Opd::U && r == Opd::S {
                        self.b.ins().iadd_imm_s(n1, 1)
                    } else {
                        n1
                    };
                    let q = if l == Opd::S && r == Opd::U {
                        self.b.ins().iadd_imm_s(n2, 1)
                    } else {
                        n2
                    };
                    let n = if kind == SynKind::Mul {
                        self.b.ins().iadd(p, q)
                    } else {
                        self.b.ins().umax(p, q)
                    };
                    let fit = self
                        .b
                        .ins()
                        .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, n, 64);
                    self.guard(fit, fb);
                    let x = if l == Opd::S {
                        self.sext_bits(b1, n1)
                    } else {
                        b1
                    };
                    let y = if r == Opd::S {
                        self.sext_bits(b2, n2)
                    } else {
                        b2
                    };
                    match kind {
                        SynKind::Add => Out::Vector(n, self.b.ins().iadd(x, y), false),
                        SynKind::Sub => Out::Vector(n, self.b.ins().isub(x, y), false),
                        SynKind::Mul => Out::Vector(n, self.b.ins().imul(x, y), false),
                        SynKind::Cmp(k) => {
                            let t = self
                                .b
                                .ins()
                                .icmp(int_cc(k, l == Opd::S || r == Opd::S), x, y);
                            Out::Scalar(self.b.ins().uextend(I64, t))
                        }
                    }
                } else {
                    let vec_first = !r.is_vec();
                    let (n, bits, mask) = arrs[0];
                    let iv = if l == Opd::B || r == Opd::B {
                        // A `std_ulogic`: `0 1 L H` (codes 2, 3, 6, 7) are its low bit.
                        let c = self.b.ins().bor_imm_s(ints[0], 4);
                        let c = self.b.ins().iadd_imm_s(c, -6);
                        let okb = self.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, c, 2);
                        self.guard(okb, fb);
                        self.b.ins().band_imm_s(ints[0], 1)
                    } else {
                        ints[0]
                    };
                    match kind {
                        SynKind::Add | SynKind::Sub => {
                            let (x, y) = if vec_first { (bits, iv) } else { (iv, bits) };
                            let s = if kind == SynKind::Add {
                                self.b.ins().iadd(x, y)
                            } else {
                                self.b.ins().isub(x, y)
                            };
                            if keep {
                                let base = usize::from(!vec_first);
                                let (le, ri, di) = (
                                    self.ld(rs[base + 1]),
                                    self.ld(rs[base + 2]),
                                    self.ld(rs[base + 3]),
                                );
                                Out::Bounds(n, s, le, ri, di)
                            } else {
                                Out::Vector(n, s, false)
                            }
                        }
                        SynKind::Mul => return Err("not a native computed in place".into()),
                        SynKind::Cmp(k) => {
                            let s_vec = if vec_first { l } else { r } == Opd::S;
                            let low = self.b.ins().band(iv, mask);
                            let (x, y) = if s_vec {
                                (self.sext_bits(bits, n), self.sext_bits(low, n))
                            } else {
                                // The integer's low `n + 1` bits as a signed value.
                                let small = self.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, n, 64);
                                self.guard(small, fb);
                                let len = self.b.ins().iadd_imm_s(n, 1);
                                let lm = self.low_mask(len);
                                let low = self.b.ins().band(iv, lm);
                                (bits, self.sext_bits(low, len))
                            };
                            let (x, y) = if vec_first { (x, y) } else { (y, x) };
                            let t = self.b.ins().icmp(int_cc(k, true), x, y);
                            Out::Scalar(self.b.ins().uextend(I64, t))
                        }
                    }
                }
            }
            // Unary `+ - abs` of the Synopsys packages: `-` is `0 - L` as `(n-1 downto 0)`, the
            // operand stays as it is for `+` and a non-negative `abs` (no weak bit: `pure`).
            Op::Syn(Syn::Unary { neg, abs, keep }) => {
                let (n, bits, _) = arrs[0];
                let (le, ri, di) = (self.ld(rs[1]), self.ld(rs[2]), self.ld(rs[3]));
                let ng = self.b.ins().ineg(bits);
                if !neg {
                    Out::Bounds(n, bits, le, ri, di)
                } else if !abs {
                    if keep {
                        Out::Bounds(n, ng, le, ri, di)
                    } else {
                        Out::Vector(n, ng, false)
                    }
                } else {
                    let nm1 = self.b.ins().isub(n, c1);
                    let sh = self.b.ins().ushr(bits, nm1);
                    let top = self.b.ins().band(sh, c1);
                    let flip = self.b.ins().icmp_imm_s(IntCC::NotEqual, top, 0);
                    let res = self.b.ins().select(flip, ng, bits);
                    if keep {
                        Out::Bounds(n, res, le, ri, di)
                    } else {
                        let top = self.b.ins().iadd_imm_s(n, -1);
                        let l2 = self.b.ins().select(flip, top, le);
                        let r2 = self.b.ins().select(flip, c0, ri);
                        let d2 = self.b.ins().select(flip, c1, di);
                        Out::Bounds(n, res, l2, r2, d2)
                    }
                }
            }
            Op::NumGate(g) | Op::VecGate(g) => {
                let ((n1, _, mask), (n2, _, _)) = (arrs[0], arrs[1]);
                let same = self.b.ins().icmp(IntCC::Equal, n1, n2);
                self.guard(same, fb);
                let (x, y) = (four(&planes[0]), four(&planes[1]));
                let r = self.gate_planes(gate_lop(g), x, y, mask);
                Out::Planes(n1, vec![r], matches!(op, Op::VecGate(_)))
            }
            Op::NumNot | Op::VecNot => {
                let (n, _, mask) = arrs[0];
                let x = four(&planes[0]);
                let r = self.gate_planes(yavs_ir::LOp::Not, x, x, mask);
                Out::Planes(n, vec![r], op == Op::VecNot)
            }
            // Two's complement in the low `n` bits (the most negative value wraps onto itself).
            Op::Neg => {
                let (n, bits, _) = arrs[0];
                Out::Vector(n, self.b.ins().ineg(bits), false)
            }
            // Negated when the top bit is set: xor with the sign mask and subtract it.
            Op::Abs => {
                let (n, bits, _) = arrs[0];
                let nm1 = self.b.ins().isub(n, c1);
                let top = self.b.ins().ushr(bits, nm1);
                let sign = self.b.ins().band(top, c1);
                let m = self.b.ins().ineg(sign);
                let x = self.b.ins().bxor(bits, m);
                Out::Vector(n, self.b.ins().isub(x, m), false)
            }
            // Any element not `0 1 L H` (plane 1 set, plane 3 clear).
            Op::IsX(true) => {
                note_site(0);
                let (_, _, mask) = arrs[0];
                Out::Scalar(self.is_x_code(&[(four(&planes[0]), mask)]))
            }
            Op::Reduce(g) => {
                note_site(0);
                let (_, _, mask) = arrs[0];
                Out::Scalar(self.reduce_code(g, &[(four(&planes[0]), mask)]))
            }
            // Only `0 1 L H` got here: the bits as `(n-1 downto 0)`, `xmap` unused.
            Op::To01 => {
                let (n, bits, _) = arrs[0];
                Out::Vector(n, bits, false)
            }
            _ => return Err("not a native computed in place".into()),
        };
        self.ieee_put(pc, inst, f, native, args, d, out, fb, done)
    }

    /// The end of `ieee_native`: what it computed stored in `d` (an array in the temporary
    /// area), then the native call on the rare way `fb`; both go on at `done`.
    #[allow(clippy::too_many_arguments)]
    fn ieee_put(
        &mut self,
        pc: u32,
        inst: &Inst,
        f: &Func,
        native: yavs_ir::NativeId,
        args: yavs_ir::Regs,
        d: Reg,
        out: Out,
        fb: Block,
        done: Block,
    ) -> Result<(), String> {
        let (c0, c1) = (self.c64(0), self.c64(1));
        // The words of a result copied into an element (`in_place_results`): stored into its
        // temporary only where the code leaves before that copy (`fill_result`).
        let fuse = self.results.get(&pc).copied();
        let mut lazy: Option<Lazy> = None;
        match out {
            Out::Scalar(v) => self.st(d, v),
            out => {
                let ones = self.c64(-1);
                let (n, blocks, up, bounds) = match out {
                    Out::Vector(n, bits, up) => (n, vec![[bits, ones]], up, None),
                    Out::Planes(n, b, up) => (n, b, up, None),
                    Out::Bounds(n, bits, l, r, dd) => {
                        (n, vec![[bits, ones]], false, Some((l, r, dd)))
                    }
                    Out::Scalar(_) => unreachable!(),
                };
                let (left, right, down) = match bounds {
                    Some(b) => b,
                    None if up => (c1, n, c0),
                    None => (self.b.ins().iadd_imm_s(n, -1), c0, c1),
                };
                // Every block but the last is whole.
                let last = blocks.len() as i64 - 1;
                let mask = match self.const_of(n) {
                    Some(k) => self.c64(low_bits((k - 64 * last) as u64) as i64),
                    None => {
                        let k = self.b.ins().iadd_imm_s(n, -64 * last);
                        self.low_mask(k)
                    }
                };
                let bytes = i64::from(PUT_SMALL_BYTES) + 32 * last;
                let sz = self.c64(bytes);
                // Not zeroed: the words below cover every byte, stored here or, for a result
                // copied from its words, on a way out (`fill_result`).
                let (at, p) = self.temp_alloc_z(sz, fb, false);
                let data = self
                    .b
                    .ins()
                    .iadd_imm_s(at, (16 + yavs_ir::DOPE_DIM_BYTES) as i64);
                let dope = self.b.ins().iadd_imm_s(at, 16);
                let mut words = vec![data, dope, left, right, down];
                for (k, [p0, p1]) in blocks.into_iter().enumerate() {
                    let m = if k as i64 == last { mask } else { ones };
                    let w0 = self.b.ins().band(p0, m);
                    let w1 = self.b.ins().band(p1, m);
                    words.extend([w0, w1, c0, c0]);
                }
                debug_assert_eq!(8 * words.len() as i64, bytes, "the words cover the object");
                if fuse.is_some() {
                    // The planes 2 and 3 are zeroed with the rest at the way out.
                    let first = [words[5], words[6], c0, c0];
                    let put = words
                        .into_iter()
                        .enumerate()
                        .filter(|&(k, _)| k < 5 || (k - 5) % 4 < 2)
                        .map(|(k, w)| (8 * k as i32, w))
                        .collect();
                    lazy = Some((at, put, first, data, bytes as u64));
                } else {
                    let gf = self.gf;
                    for (k, w) in words.into_iter().enumerate() {
                        self.b.ins().store(gf, w, p, 8 * k as i32);
                    }
                }
                self.st(d, at);
            }
        }
        // Frame mode: the result goes on as a parameter of `done`.
        let carry = self.nat.is_none();
        let res = self.cache[d.0 as usize].filter(|_| carry);
        // A result copied from its words: the temporary's address, the words to store there,
        // the copy's source words and the data pointer go on as parameters too.
        let fill = |ja: &mut Vec<BlockArg>, hp: Value, put: &[Value], w: &[Value; 4], pv| {
            ja.push(BlockArg::Value(hp));
            ja.extend(put.iter().chain(w).map(|&v| BlockArg::Value(v)));
            ja.push(BlockArg::Value(pv));
        };
        let mut jargs: Vec<BlockArg> = res.map(BlockArg::Value).into_iter().collect();
        if let Some((hp, put, w, pv, _)) = &lazy {
            let put: Vec<Value> = put.iter().map(|x| x.1).collect();
            fill(&mut jargs, *hp, &put, w, *pv);
        }
        self.b.ins().jump(done, &jargs);
        self.b.switch_to_block(fb);
        self.clear();
        self.rare(1);
        let ops = std::mem::take(&mut self.inplace);
        self.make_temps(f, &ops);
        self.native_direct(pc, inst, f, native, args, Some(d))?;
        let alt = res.map(|_| match self.cache[d.0 as usize] {
            Some(v) => v,
            None => self.b.ins().load(I64, self.rf, self.regs, d.0 as i32 * 8),
        });
        let mut jargs: Vec<BlockArg> = alt.map(BlockArg::Value).into_iter().collect();
        if let Some((_, put, _, _, _)) = &lazy {
            // The native's own result: its words read back, nothing to store (`at` 0). A
            // lookup that fails leaves at the `Load` after the call, the result made.
            let out = self.b.create_block();
            self.b.set_cold_block(out);
            let dv = self.ld(d);
            let pd = self.host(dv, Some(d), Op::C(0), Op::C(8), false, out);
            let gf = self.gf;
            let pv = self.b.ins().load(I64, gf, pd, 0);
            let px = self.host(pv, None, Op::C(0), Op::C(32), false, out);
            let w = [0, 1, 2, 3].map(|k| self.b.ins().load(I64, gf, px, 8 * k));
            let z0 = self.c64(0);
            let z = vec![z0; put.len()];
            fill(&mut jargs, z0, &z, &w, pv);
            self.b.ins().jump(done, &jargs);
            self.b.switch_to_block(out);
            self.leave_at(pc + 1);
        } else {
            self.b.ins().jump(done, &jargs);
        }
        let p = res.map(|_| self.b.append_block_param(done, I64));
        let mut par = || self.b.append_block_param(done, I64);
        let lazy = lazy.map(|(_, put, _, _, bytes)| {
            let at = par();
            let put: Vec<(i32, Value)> = put.into_iter().map(|(o, _)| (o, par())).collect();
            (at, put, [par(), par(), par(), par()], par(), bytes)
        });
        self.start(done);
        if let Some(p) = p {
            self.cache[d.0 as usize] = Some(p);
        }
        if let (Some((at, put, words, p, bytes)), Some(r)) = (lazy, fuse) {
            note_site(10);
            let fl = ResFill {
                load: r.load,
                copy: r.copy,
                at,
                bytes,
                put,
                words,
                p,
            };
            for at in r.load..=r.copy {
                self.fills.insert(at, fl.clone());
            }
            self.resfill = Some(fl);
        }
        Ok(())
    }

    /// Store the words of a result copied from them (`ResFill`) into its temporary before the
    /// code leaves at `pc`, where the interpreter may read it; nothing on the native's way.
    fn fill_result(&mut self, pc: u32) {
        // (Called at every way out: no lookup in a function without such a result.)
        if self.fills.is_empty() {
            return;
        }
        let Some(fl) = self.fills.get(&pc).cloned() else {
            return;
        };
        let (put, on) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(fl.at, put, &[], on, &[]);
        self.b.switch_to_block(put);
        // The area may have moved since (a callback): its base now, the offset in the address.
        let base = self.mem_ld(MEM_TEMP);
        let off = self.b.ins().band_imm_u(fl.at, 0xffff_ffff);
        let hp = self.b.ins().iadd(base, off);
        self.zero_range(hp, 0, fl.bytes);
        let gf = self.gf;
        for &(o, w) in &fl.put {
            self.b.ins().store(gf, w, hp, o);
        }
        self.b.ins().jump(on, &[]);
        self.b.switch_to_block(on);
    }
}

/// Whether `LogicOp` of `op` is lowered here (the others are the interpreter's).
fn logic_inline(op: yavs_ir::LOp) -> bool {
    use yavs_ir::LOp::*;
    matches!(
        op,
        And | Or | Nand | Nor | Xor | Xnor | Not | ToX01 | ToUx01 | To01
    )
}

/// Bit-parallel std_ulogic classes of a block of 64 elements (`yavs-logic` planes: code bits 0 to
/// 3 in planes 0 to 3).
impl Gen<'_> {
    fn not64(&mut self, x: Value) -> Value {
        self.b.ins().bnot(x)
    }
    fn is_u(&mut self, x: [Value; 4]) -> Value {
        let o = self.b.ins().bor(x[0], x[1]);
        let o = self.b.ins().bor(o, x[2]);
        let o = self.b.ins().bor(o, x[3]);
        self.not64(o)
    }
    /// `0` or `L`: not bit 3, bit 1 and not bit 0.
    fn is0(&mut self, x: [Value; 4]) -> Value {
        let nd = self.b.ins().band_not(x[1], x[3]);
        self.b.ins().band_not(nd, x[0])
    }
    /// `1` or `H`.
    fn is1(&mut self, x: [Value; 4]) -> Value {
        let nd = self.b.ins().band_not(x[1], x[3]);
        self.b.ins().band(nd, x[0])
    }

    /// One block of `op`: planes 0 and 1 of the result (2 and 3 are zero).
    fn logic_block(&mut self, op: yavs_ir::LOp, x: [Value; 4], y: [Value; 4]) -> [Value; 2] {
        use yavs_ir::LOp::*;
        let ins = |g: &mut Self| {
            let (ux, uy) = (g.is_u(x), g.is_u(y));
            g.b.ins().bor(ux, uy)
        };
        let and = |g: &mut Self| {
            let (zx, zy) = (g.is0(x), g.is0(y));
            let z = g.b.ins().bor(zx, zy);
            let u = ins(g);
            let (ox, oy) = (g.is1(x), g.is1(y));
            let one = g.b.ins().band(ox, oy);
            let nu = g.b.ins().bnot(u);
            let nz = g.b.ins().band_not(nu, z);
            [nz, g.b.ins().bor(z, one)]
        };
        let or = |g: &mut Self| {
            let (ox, oy) = (g.is1(x), g.is1(y));
            let o = g.b.ins().bor(ox, oy);
            let u = ins(g);
            let (zx, zy) = (g.is0(x), g.is0(y));
            let zz = g.b.ins().band(zx, zy);
            let nu = g.b.ins().bnot(u);
            let a = g.b.ins().band_not(nu, zz);
            let b = g.b.ins().band(nu, zz);
            [g.b.ins().bor(o, a), g.b.ins().bor(o, b)]
        };
        let xor = |g: &mut Self| {
            let u = ins(g);
            let (zx, ox) = (g.is0(x), g.is1(x));
            let (zy, oy) = (g.is0(y), g.is1(y));
            let kx = g.b.ins().bor(zx, ox);
            let ky = g.b.ins().bor(zy, oy);
            let k = g.b.ins().band(kx, ky);
            let v = g.b.ins().bxor(ox, oy);
            let nk = g.b.ins().bnot(k);
            let nu = g.b.ins().bnot(u);
            let t = g.b.ins().bor(nk, v);
            [g.b.ins().band(nu, t), g.b.ins().band(nu, k)]
        };
        let not = |g: &mut Self, r: [Value; 2]| {
            // Not of the planes 0 and 1 (planes 2 and 3 are zero): `[!u & !one, zero | one]`.
            let x2 = [r[0], r[1], g.c64(0), g.c64(0)];
            let (u, o, z) = (g.is_u(x2), g.is1(x2), g.is0(x2));
            let a = g.b.ins().bor(u, o);
            [g.b.ins().bnot(a), g.b.ins().bor(z, o)]
        };
        match op {
            And => and(self),
            Or => or(self),
            Xor => xor(self),
            Nand => {
                let r = and(self);
                not(self, r)
            }
            Nor => {
                let r = or(self);
                not(self, r)
            }
            Xnor => {
                let r = xor(self);
                not(self, r)
            }
            Not => {
                let (u, o, z) = (self.is_u(x), self.is1(x), self.is0(x));
                let a = self.b.ins().bor(u, o);
                [self.b.ins().bnot(a), self.b.ins().bor(z, o)]
            }
            ToX01 => {
                let (o, z) = (self.is1(x), self.is0(x));
                [self.b.ins().bnot(z), self.b.ins().bor(z, o)]
            }
            ToUx01 => {
                let (o, z, u) = (self.is1(x), self.is0(x), self.is_u(x));
                let a = self.b.ins().bor(z, u);
                [self.b.ins().bnot(a), self.b.ins().bor(z, o)]
            }
            To01 => [self.is1(x), self.c64(-1)],
            _ => unreachable!("not lowered inline"),
        }
    }

    /// `Inst::LogicOp` of a logic array pair, block by block (64 elements, four planes of 8
    /// bytes); the planes beyond the length are zero.
    #[allow(clippy::too_many_arguments)]
    fn logic_op(
        &mut self,
        pc: u32,
        inst: &Inst,
        f: &Func,
        op: yavs_ir::LOp,
        dst: Reg,
        a: Reg,
        b: Reg,
        n: Reg,
    ) {
        let (slow, join) = self.slow_path_x(pc, inst, f);
        let unary = op.unary();
        // One block of a known count: straight code, the mask a constant.
        if let Some(k) = self.kint(n).filter(|k| (1..=64).contains(k)) {
            let av = self.ld(a);
            let pa = self.host(av, Some(a), Op::C(0), Op::C(32), false, slow);
            let pb = if unary {
                pa
            } else {
                let bv = self.ld(b);
                self.host(bv, Some(b), Op::C(0), Op::C(32), false, slow)
            };
            let dv = self.ld(dst);
            let pd = self.host(dv, Some(dst), Op::C(0), Op::C(32), true, slow);
            let gf = self.gf;
            let zero = self.c64(0);
            let (mut x, mut y) = ([zero; 4], [zero; 4]);
            for j in 0..4 {
                x[j] = self.b.ins().load(I64, gf, pa, j as i32 * 8);
                y[j] = if unary {
                    x[j]
                } else {
                    self.b.ins().load(I64, gf, pb, j as i32 * 8)
                };
            }
            let r = self.logic_block(op, x, y);
            let mask = (u64::MAX >> (64 - k)) as i64;
            for (j, w) in r.into_iter().take(2).enumerate() {
                let w = if k == 64 {
                    w
                } else {
                    self.b.ins().band_imm_s(w, mask)
                };
                self.b.ins().store(gf, w, pd, j as i32 * 8);
            }
            self.b.ins().store(gf, zero, pd, 16);
            self.b.ins().store(gf, zero, pd, 24);
            self.join(join);
            return;
        }
        let cnt = self.ld(n);
        let small = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, cnt, 1 << 32);
        self.guard(small, slow);
        let c63 = self.b.ins().iadd_imm_s(cnt, 63);
        let nblk = self.b.ins().ushr_imm_s(c63, 6);
        let bytes = self.b.ins().ishl_imm_s(nblk, 5);
        let av = self.ld(a);
        let pa = self.host(av, Some(a), Op::C(0), Op::V(bytes), false, slow);
        let pb = if unary {
            pa
        } else {
            let bv = self.ld(b);
            self.host(bv, Some(b), Op::C(0), Op::V(bytes), false, slow)
        };
        let dv = self.ld(dst);
        let pd = self.host(dv, Some(dst), Op::C(0), Op::V(bytes), true, slow);
        let (head, body, done) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let i = self.b.append_block_param(head, I64);
        let zero = self.c64(0);
        self.b.ins().jump(head, &[BlockArg::Value(zero)]);
        self.b.switch_to_block(head);
        let more = self.b.ins().icmp(IntCC::UnsignedLessThan, i, nblk);
        self.brif_split(more, body, done);
        self.b.switch_to_block(body);
        let off = self.b.ins().ishl_imm_s(i, 5);
        let (qa, qb, qd) = (
            self.b.ins().iadd(pa, off),
            self.b.ins().iadd(pb, off),
            self.b.ins().iadd(pd, off),
        );
        let gf = self.gf;
        let mut x = [zero; 4];
        let mut y = [zero; 4];
        for k in 0..4 {
            x[k] = self.b.ins().load(I64, gf, qa, k as i32 * 8);
            y[k] = if unary {
                x[k]
            } else {
                self.b.ins().load(I64, gf, qb, k as i32 * 8)
            };
        }
        let r = self.logic_block(op, x, y);
        // The last block keeps its elements only.
        let base = self.b.ins().ishl_imm_s(i, 6);
        let rem = self.b.ins().isub(cnt, base);
        let one = self.c64(1);
        let bit = self.b.ins().ishl(one, rem);
        let low = self.b.ins().iadd_imm_s(bit, -1);
        let fullb = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, rem, 64);
        let ones = self.c64(-1);
        let mask = self.b.ins().select(fullb, ones, low);
        let (r0, r1) = (self.b.ins().band(r[0], mask), self.b.ins().band(r[1], mask));
        self.b.ins().store(gf, r0, qd, 0);
        self.b.ins().store(gf, r1, qd, 8);
        self.b.ins().store(gf, zero, qd, 16);
        self.b.ins().store(gf, zero, qd, 24);
        let next = self.b.ins().iadd_imm_s(i, 1);
        self.b.ins().jump(head, &[BlockArg::Value(next)]);
        self.b.switch_to_block(done);
        self.join(join);
    }

    /// `Inst::NewFrame` on a native frame: a frame-pinned temporary of `dsize` descriptor bytes and
    /// `size` data bytes (copied from `data`, or the `fill` bytes at `data` repeated), which the
    /// frame's statements then keep (`temp_base`).
    #[allow(clippy::too_many_arguments)]
    fn new_frame(
        &mut self,
        pc: u32,
        inst: &Inst,
        dst: Reg,
        desc: Reg,
        dsize: u32,
        data: Reg,
        size: Reg,
        fill: u32,
    ) {
        let (slow, join) = self.slow_path(pc, inst);
        let sz = self.ld(size);
        // Over 4 GiB is the interpreter's error; a size that is no multiple of the element is its
        // internal error.
        let mut okc = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, sz, 1 << 32);
        if fill != 0 {
            let r = self.b.ins().urem_imm_u(sz, i64::from(fill));
            let rz = self.b.ins().icmp_imm_s(IntCC::Equal, r, 0);
            okc = self.b.ins().band(okc, rz);
        }
        self.guard(okc, slow);
        // A fill of a zero byte of the constant pool is the zeroing `temp_alloc` does already.
        let zero_fill = fill == 1 && self.const_byte(data) == Some(0);
        // The sources before the allocation: a failure leaves nothing changed.
        let pdesc = (dsize != 0).then(|| {
            let dv = self.ld(desc);
            self.host(
                dv,
                Some(desc),
                Op::C(0),
                Op::C(u64::from(dsize)),
                false,
                slow,
            )
        });
        let n_src = if fill == 0 {
            Op::V(sz)
        } else {
            Op::C(u64::from(fill))
        };
        let psrc = (!zero_fill).then(|| {
            let dv = self.ld(data);
            self.host(dv, Some(data), Op::C(0), n_src, false, slow)
        });
        let total = self.b.ins().iadd_imm_s(sz, i64::from(dsize));
        let (at, p) = self.temp_alloc(total, slow);
        if let Some(pd) = pdesc {
            if dsize <= 64 && dsize.is_multiple_of(8) {
                // A few words: loads, then stores (the new object overlaps nothing).
                let words: Vec<Value> = (0..dsize / 8)
                    .map(|k| self.b.ins().load(I64, self.gf, pd, k as i32 * 8))
                    .collect();
                for (k, w) in words.into_iter().enumerate() {
                    self.b.ins().store(self.gf, w, p, k as i32 * 8);
                }
            } else {
                let ds = self.c64(i64::from(dsize));
                self.b.ins().call(self.imp.mov, &[p, pd, ds]);
            }
        }
        let val = self.b.ins().iadd_imm_s(p, i64::from(dsize));
        match psrc {
            None => {}
            Some(ps) if fill == 0 => {
                self.b.ins().call(self.imp.mov, &[val, ps, sz]);
            }
            Some(ps) => {
                let count = self.b.ins().udiv_imm_u(sz, i64::from(fill));
                let fv = self.c64(i64::from(fill));
                self.b.ins().call(self.imp.fill, &[val, ps, count, fv]);
            }
        }
        // The frame's own statements must not free the object.
        if let Some(TempBase::Cell(cell)) = self.nat.as_ref().map(|n| n.temp_base) {
            let end = self.mem_ld(MEM_TEMP_LEN);
            self.b.ins().store(MemFlagsData::trusted(), end, cell, 0);
        }
        self.st(dst, at);
        self.join(join);
    }

    /// `Inst::Fill` on a native frame: `n` copies of the `size` bytes at `elem` from `dst` on.
    fn fill_inst(&mut self, pc: u32, inst: &Inst, dst: Reg, elem: Reg, n: Reg, size: u32) {
        let (slow, join) = self.slow_path(pc, inst);
        let cnt = self.ld(n);
        let sc = self.c64(i64::from(size));
        let (total, o) = self.b.ins().umul_overflow(cnt, sc);
        let no = self.b.ins().bxor_imm_s(o, 1);
        self.guard(no, slow);
        let ev = self.ld(elem);
        let pe = self.host(
            ev,
            Some(elem),
            Op::C(0),
            Op::C(u64::from(size)),
            false,
            slow,
        );
        let dv = self.ld(dst);
        let pd = self.host(dv, Some(dst), Op::C(0), Op::V(total), true, slow);
        // The element is read before anything is written (it may lie in the target).
        let src = if size == 1 {
            pe
        } else {
            let ss = self.b.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                size,
                3,
            ));
            let stage = self.b.ins().stack_addr(I64, ss, 0);
            self.b.ins().call(self.imp.mov, &[stage, pe, sc]);
            stage
        };
        self.b.ins().call(self.imp.fill, &[pd, src, cnt, sc]);
        self.join(join);
    }
}

/// The kernel-facing instructions: signal reads, clock edges, drives and waits, inline or through
/// the small callbacks of `rt.rs`, as the LLVM tier's generator does (`TierSig` table entries,
/// `yavs_rt_drive*`, `yavs_rt_wait*`), instead of `yavs_rt_signal` for each.
impl Gen<'_> {
    /// A field of a `TierSig` entry (kernel memory: no alias region).
    fn ent_ld(&mut self, ent: Value, field: i64) -> Value {
        self.b
            .ins()
            .load(I64, MemFlagsData::trusted(), ent, field as i32)
    }

    /// The value register `r` holds when the generator knows it.
    fn kint(&self, r: Reg) -> Option<i64> {
        match self.known.get(r.0 as usize) {
            Some(Some(Known::Int(v))) => Some(*v),
            _ => None,
        }
    }

    /// Signal operations have no native-frame variant.
    fn no_native(&mut self) -> bool {
        if self.nat.is_some() {
            self.bad = Some("signal operation".into());
        }
        self.nat.is_some()
    }

    /// `slow_path` for a signal operation: the slow block calls `yavs_rt_signal` (`edge`).
    fn slow_signal(&mut self, pc: u32, edge: u32) -> (Block, Block) {
        let (block, join) = (self.b.create_block(), self.b.create_block());
        if self.nat.is_none() {
            let rs = self.pend_live(pc);
            if !rs.is_empty() {
                self.snaps.insert(block, rs);
            }
        }
        self.slows.push(Slow {
            block,
            join,
            pc,
            keep: false,
            edge: Some(edge),
            read: None,
            endstmt: false,
            xstep: false,
        });
        (block, join)
    }

    /// Start a block of a multi-block lowering.
    fn start(&mut self, bb: Block) {
        self.b.switch_to_block(bb);
        self.clear();
    }

    /// Builds that count only: the cold way `way` ran (`yavs_rt_rare`, `cb_rare_*`).
    fn rare(&mut self, way: u32) {
        if COUNTING {
            let w = self.c32(way);
            self.b.ins().call(self.imp.rare, &[w]);
        }
    }

    /// `cond ? t : f` with block arguments `v`: a branch on `cond`.
    fn branch(&mut self, cond: Value, t: Block, f: Block) {
        self.brif_split(cond, t, f);
    }

    /// The constant reference in registers `sig`, `sig + 1`, inside its instance signal, and that
    /// signal's facts: its table entry has the form they say, so nothing needs a test.
    fn sig_known(&self, sig: Reg) -> Option<(SigConst, yavs_ir::SigFact)> {
        let facts = self.facts?;
        if let Some(&s) = self.sdyn.iter().find(|s| s.dst == sig) {
            return Some((s, facts.sig(s.sig)?));
        }
        let sv = self.sigval.filter(|sv| sv.dst == sig).or_else(|| {
            let (v, len) = (self.kint(sig)?, self.kint(Reg(sig.0 + 1))?);
            Some(SigConst {
                dst: sig,
                sig: (v as u64 >> 32) as u32,
                off: v & 0xffff_ffff,
                len,
                run: false,
            })
        })?;
        let f = facts.sig(sv.sig)?;
        (sv.len >= 1 && sv.off + sv.len <= i64::from(f.len)).then_some((sv, f))
    }

    /// The `SigRead` next writes all `bytes` at `addr`: every way of a read writes its whole value,
    /// a logic one in 32-byte plane blocks (the facts know a logic signal: only those have codes or
    /// planes), any other at least a byte per element.
    fn read_covers(&self, next: Option<&Inst>, addr: Reg, bytes: u32) -> bool {
        let Some(&Inst::SigRead { dst, sig }) = next else {
            return false;
        };
        let bytes = i64::from(bytes);
        if dst != addr || !(1..=32).contains(&bytes) {
            return false;
        }
        let logic = |l: i64| {
            self.sig_known(sig)
                .is_some_and(|(sv, f)| sv.len == l && f.es == 0 && (f.planes || f.codes))
        };
        self.kint(Reg(sig.0 + 1))
            .is_some_and(|l| l >= bytes || l >= 1 && logic(l))
    }

    /// The element `sv` starts at.
    fn sv_off(&mut self, sv: SigConst) -> Value {
        if sv.run {
            let v = self.ld(sv.dst);
            self.lo32(v)
        } else {
            self.c64(sv.off)
        }
    }

    /// `sig_read_known` will read reference `sig`: a load with no test, no block and no call.
    fn sig_read_inline(&self, sig: Reg) -> bool {
        self.sig_known(sig).is_some_and(|(sv, f)| {
            sv.off <= i64::from(i32::MAX / 2) && (f.codes || f.planes || matches!(f.es, 1 | 4 | 8))
        })
    }

    /// The `TierSig` entry of the instance signal that reference registers `sig`, `sig + 1` name,
    /// and the element offset in it; takes `slow` unless the reference is a plain one of `len`
    /// elements (any number but 0 for `None`) to an instance signal the table has.
    fn sig_entry(&mut self, sig: Reg, len: Option<i64>, slow: Block) -> (Value, Value) {
        // The `SigVal` of constants before it: the function's entry tested the table.
        if let Some(sv) = self
            .sigval
            .filter(|sv| sv.dst == sig)
            .or_else(|| self.sig_known(sig).map(|k| k.0))
            && len.map_or(sv.len != 0, |k| k == sv.len)
        {
            let tab = self
                .b
                .ins()
                .load(I64, self.mf.with_readonly(), self.mem, MEM_SIGTAB as i32);
            let ent = self.b.ins().iadd_imm_s(tab, i64::from(sv.sig) * SIG_ENT);
            let off = self.sv_off(sv);
            return (ent, off);
        }
        let (v, l) = (self.ld(sig), self.ld(Reg(sig.0 + 1)));
        // A constant reference to a signal the entry's table test covers needs no test of its own.
        if self.sig_ok
            && let (Some(cv), Some(cl)) = (self.const_of(v), self.const_of(l))
            && (cv as u64 >> 32) <= u64::from(self.sig_max)
            && len.map_or(cl != 0, |k| k == cl)
        {
            let tab = self
                .b
                .ins()
                .load(I64, self.mf.with_readonly(), self.mem, MEM_SIGTAB as i32);
            let ent = self
                .b
                .ins()
                .iadd_imm_s(tab, (cv as u64 >> 32) as i64 * SIG_ENT);
            return (ent, self.c64(cv & 0xffff_ffff));
        }
        let base = self.b.ins().ushr_imm_s(v, 32);
        let off = self.lo32(v);
        let n = self.mem_ld(MEM_SIGTAB_LEN);
        let has = self.b.ins().icmp(IntCC::UnsignedLessThan, base, n);
        let want = match len {
            Some(k) => self.b.ins().icmp_imm_s(IntCC::Equal, l, k),
            None => self.b.ins().icmp_imm_s(IntCC::NotEqual, l, 0),
        };
        let okc = self.b.ins().band(has, want);
        self.guard(okc, slow);
        let tab = self.mem_ld(MEM_SIGTAB);
        let at = self.b.ins().imul_imm_s(base, SIG_ENT);
        let ent = self.b.ins().iadd(tab, at);
        (ent, off)
    }

    /// `Inst::SigReadScalar` of a logic signal: the byte of its codes, else the four plane bits of
    /// the kernel's blocks; the bytes of an enumeration, integer, boolean or real signal; anything
    /// else through `TierHost::signal`.
    fn sig_read_scalar(&mut self, pc: u32, dst: Reg, sig: Reg) {
        if self.sig_read_known(dst, sig) {
            return;
        }
        // (A native frame is materialised where the table has no answer: `slow_signal`.)
        let (slow, join) = self.slow_signal(pc, 0);
        let (ent, off) = self.sig_entry(sig, None, slow);
        let len = self.ent_ld(ent, SIG_LEN);
        let (bytes, planes) = (self.b.create_block(), self.b.create_block());
        let in_codes = self.b.ins().icmp(IntCC::UnsignedLessThan, off, len);
        self.branch(in_codes, bytes, planes);
        self.start(bytes);
        let codes = self.ent_ld(ent, SIG_CODES);
        let p = self.b.ins().iadd(codes, off);
        let byte = self.b.ins().uload8(I64, MemFlagsData::trusted(), p, 0);
        self.st(dst, byte);
        self.b.ins().jump(join, &[]);
        self.start(planes);
        let v = self.sig_read_other(ent, off, slow);
        self.st(dst, v);
        self.join(join);
    }

    /// `Inst::SigReadScalar` of the `SigVal` before it (`fixed_read`): the entry's table was tested
    /// at the function's entry and neither the table nor its entries change during a simulation
    /// (`TierHost::view`), so they load read-only. A signal with no code for the element goes
    /// to the other forms, out of line: the form depends on the instance, a body does not fix it.
    fn sig_read_fixed(&mut self, pc: u32, dst: Reg, sv: SigConst) {
        if self.sig_read_known(dst, sv.dst) {
            return;
        }
        let (sig, off) = (sv.sig, sv.off);
        let (step, join) = self.slow_signal(pc, 0);
        let other = self.b.create_block();
        let ro = self.mf.with_readonly();
        let tab = self.b.ins().load(I64, ro, self.mem, MEM_SIGTAB as i32);
        let at = i64::from(sig) * SIG_ENT;
        let ero = MemFlagsData::trusted().with_readonly();
        let field = |g: &mut Self, f: i64| g.b.ins().load(I64, ero, tab, (at + f) as i32);
        let codes = field(self, SIG_CODES);
        // No codes is length 0 and a null pointer; element 0 needs only the second.
        let has = if off == 0 {
            self.b.ins().icmp_imm_s(IntCC::NotEqual, codes, 0)
        } else {
            let len = field(self, SIG_LEN);
            self.b
                .ins()
                .icmp_imm_s(IntCC::UnsignedGreaterThan, len, off)
        };
        self.guard(has, other);
        let byte = self
            .b
            .ins()
            .uload8(I64, MemFlagsData::trusted(), codes, off as i32);
        self.st(dst, byte);
        self.slows.push(Slow {
            block: other,
            join,
            pc,
            keep: false,
            edge: None,
            read: Some(FixedRead {
                tab,
                at,
                off,
                dst,
                step,
            }),
            endstmt: false,
            xstep: false,
        });
        // The value stays in hand after the join, a register stored here too.
        self.join_with(join, &[dst.0]);
    }

    /// `Inst::SigReadScalar` of a reference and form the generator knows (`sig_known`): the load
    /// of that form, no test and no other block; false when it knows neither.
    fn sig_read_known(&mut self, dst: Reg, sig: Reg) -> bool {
        let Some((sv, f)) = self.sig_known(sig) else {
            return false;
        };
        if !self.sig_read_inline(sig) {
            return false;
        }
        let ro = self.mf.with_readonly();
        let tab = self.b.ins().load(I64, ro, self.mem, MEM_SIGTAB as i32);
        let at = i64::from(sv.sig) * SIG_ENT;
        let ero = MemFlagsData::trusted().with_readonly();
        let field = |g: &mut Self, k: i64| g.b.ins().load(I64, ero, tab, (at + k) as i32);
        let t = MemFlagsData::trusted();
        let v = if f.codes {
            let codes = field(self, SIG_CODES);
            if sv.run {
                let o = self.sv_off(sv);
                let p = self.b.ins().iadd(codes, o);
                self.b.ins().uload8(I64, t, p, 0)
            } else {
                self.b.ins().uload8(I64, t, codes, sv.off as i32)
            }
        } else {
            let first = field(self, SIG_OFF);
            let o = self.sv_off(sv);
            let e = self.b.ins().iadd(first, o);
            if f.planes {
                let blocks = field(self, SIG_PLANES);
                self.plane_code(blocks, e)
            } else {
                let data = field(self, SIG_BYTES);
                let at = self.b.ins().imul_imm_s(e, i64::from(f.es));
                let p = self.b.ins().iadd(data, at);
                match f.es {
                    1 => self.b.ins().uload8(I64, t, p, 0),
                    4 => self.b.ins().sload32(t, p, 0),
                    _ => self.b.ins().load(I64, t, p, 0),
                }
            }
        };
        self.st(dst, v);
        true
    }

    /// The code of kernel element `e` from the four planes of its plane block.
    fn plane_code(&mut self, blocks: Value, e: Value) -> Value {
        let blk = self.b.ins().ushr_imm_s(e, 6);
        let at = self.b.ins().ishl_imm_s(blk, 5);
        let pb = self.b.ins().iadd(blocks, at);
        let sh = self.b.ins().band_imm_s(e, 63);
        let mut code = self.c64(0);
        for k in 0..4 {
            let w = self.b.ins().load(I64, MemFlagsData::trusted(), pb, 8 * k);
            let bit = self.b.ins().ushr(w, sh);
            let bit = self.b.ins().band_imm_s(bit, 1);
            let bit = self.b.ins().ishl_imm_s(bit, i64::from(k));
            code = self.b.ins().bor(code, bit);
        }
        code
    }

    /// A read of the element at `off` of the signal at `ent` that is not in its codes: the four
    /// plane bits of a logic signal, or the bytes of an enumeration, integer, boolean or real one.
    fn sig_read_other(&mut self, ent: Value, off: Value, slow: Block) -> Value {
        let out = self.b.create_block();
        let res = self.b.append_block_param(out, I64);
        let plen = self.ent_ld(ent, SIG_PLEN);
        let inside = self.b.ins().icmp(IntCC::UnsignedLessThan, off, plen);
        self.guard(inside, slow);
        let blocks = self.ent_ld(ent, SIG_PLANES);
        let (logic, other) = (self.b.create_block(), self.b.create_block());
        let has = self.b.ins().icmp_imm_s(IntCC::NotEqual, blocks, 0);
        self.branch(has, logic, other);
        // Elements of one, four or eight bytes, a four-byte one sign-extended.
        self.start(other);
        let data = self.ent_ld(ent, SIG_BYTES);
        let has = self.b.ins().icmp_imm_s(IntCC::NotEqual, data, 0);
        self.guard(has, slow);
        let es = self.ent_ld(ent, SIG_ES);
        let first = self.ent_ld(ent, SIG_OFF);
        let e = self.b.ins().iadd(first, off);
        let at = self.b.ins().imul(e, es);
        let p = self.b.ins().iadd(data, at);
        let done = self.b.create_block();
        let v = self.b.append_block_param(done, I64);
        let (one, four, not1, not4) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let is1 = self.b.ins().icmp_imm_s(IntCC::Equal, es, 1);
        self.branch(is1, one, not1);
        self.start(not1);
        let is4 = self.b.ins().icmp_imm_s(IntCC::Equal, es, 4);
        self.branch(is4, four, not4);
        self.start(not4);
        let is8 = self.b.ins().icmp_imm_s(IntCC::Equal, es, 8);
        self.guard(is8, slow);
        let v8 = self.b.ins().load(I64, MemFlagsData::trusted(), p, 0);
        self.b.ins().jump(done, &[BlockArg::Value(v8)]);
        self.start(one);
        let v1 = self.b.ins().uload8(I64, MemFlagsData::trusted(), p, 0);
        self.b.ins().jump(done, &[BlockArg::Value(v1)]);
        self.start(four);
        let v4 = self.b.ins().sload32(MemFlagsData::trusted(), p, 0);
        self.b.ins().jump(done, &[BlockArg::Value(v4)]);
        self.start(done);
        self.b.ins().jump(out, &[BlockArg::Value(v)]);
        // A logic signal wider than its codes: the four plane bits.
        self.start(logic);
        let first = self.ent_ld(ent, SIG_OFF);
        let e = self.b.ins().iadd(first, off);
        let code = self.plane_code(blocks, e);
        self.b.ins().jump(out, &[BlockArg::Value(code)]);
        self.start(out);
        res
    }

    /// The clock-edge test `kind` of one element (`Inst::Edge`, or the `rising_edge` /
    /// `falling_edge` native, whose `TierHost::signal` entry is `edge` 1 or 2): true in place when
    /// the kernel resumed the process for that edge (`TierFrame::known`), else from the event
    /// stamp, the codes and, for the IEEE function, the `'last_value` planes; anything else
    /// through `TierHost::signal`.
    fn edge(&mut self, pc: u32, kind: yavs_ir::EdgeKind, sig: Reg, dst: Reg, edge: u32) {
        if self.no_native() {
            return;
        }
        let (slow, join) = self.slow_signal(pc, edge);
        // The form has the stamps, the codes and, for the IEEE function, the `'last_value`.
        let sure = self.sig_known(sig).is_some_and(|(sv, f)| {
            sv.len == 1 && f.stamps && f.codes && (f.last || kind.to_level())
        });
        let (ent, off) = self.sig_entry(sig, Some(1), slow);
        let signal = self.ent_ld(ent, SIG_SIGNAL);
        let first = self.ent_ld(ent, SIG_OFF);
        let elem = self.b.ins().iadd(first, off);
        // `yavs_kernel::edge_key`.
        let hi = self.b.ins().ishl_imm_s(signal, 32);
        let mid = self.b.ins().ishl_imm_s(elem, 2);
        let k = self.b.ins().bor(hi, mid);
        let key = self.b.ins().bor_imm_s(k, i64::from(kind.code()));
        let known = self.mem_ld(MEM_KNOWN);
        let held = self.b.ins().icmp(IntCC::Equal, key, known);
        let (fast, rest) = (self.b.create_block(), self.b.create_block());
        self.branch(held, fast, rest);
        self.start(fast);
        let one = self.c64(1);
        self.st(dst, one);
        self.b.ins().jump(join, &[]);
        self.start(rest);
        let stamps = self.ent_ld(ent, SIG_STAMPS);
        if !sure {
            let has = self.b.ins().icmp_imm_s(IntCC::NotEqual, stamps, 0);
            self.guard(has, slow);
        }
        let last = self.ent_ld(ent, SIG_LAST);
        if !sure {
            if !kind.to_level() {
                let has = self.b.ins().icmp_imm_s(IntCC::NotEqual, last, 0);
                self.guard(has, slow);
            }
            let len = self.ent_ld(ent, SIG_LEN);
            let inside = self.b.ins().icmp(IntCC::UnsignedLessThan, off, len);
            self.guard(inside, slow);
        }
        let at = self.b.ins().ishl_imm_s(elem, 3);
        let sp = self.b.ins().iadd(stamps, at);
        let stamp = self.b.ins().load(I64, MemFlagsData::trusted(), sp, 0);
        let cycle = self.mem_ld(MEM_CYCLE);
        let (ev, none, merge) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let res = self.b.append_block_param(merge, I64);
        let is_ev = self.b.ins().icmp(IntCC::Equal, stamp, cycle);
        self.branch(is_ev, ev, none);
        self.start(none);
        let zero = self.c64(0);
        self.b.ins().jump(merge, &[BlockArg::Value(zero)]);
        self.start(ev);
        let codes = self.ent_ld(ent, SIG_CODES);
        let cp = self.b.ins().iadd(codes, off);
        let cur = self.b.ins().uload8(I64, MemFlagsData::trusted(), cp, 0);
        let r = if kind.to_level() {
            // An event ending on the level: the code is exactly '1' (3) or '0' (2).
            let e = self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, cur, if kind.rising() { 3 } else { 2 });
            self.b.ins().uextend(I64, e)
        } else {
            let mut before = self.c64(0);
            for k in 0..2 {
                let w = self.b.ins().load(I64, MemFlagsData::trusted(), last, 8 * k);
                let bit = self.b.ins().ushr(w, elem);
                let bit = self.b.ins().band_imm_s(bit, 1);
                let bit = self.b.ins().ishl_imm_s(bit, i64::from(k));
                before = self.b.ins().bor(before, bit);
            }
            // `To_X01` of a code is '1' or '0' when its low two bits are 1 x (3 and 7 are '1' and
            // 'H', 2 and 6 '0' and 'L'); the level is bit 0.
            let (now_want, before_want) = if kind.rising() { (3, 2) } else { (2, 3) };
            let c3 = self.b.ins().band_imm_s(cur, 3);
            let a = self.b.ins().icmp_imm_s(IntCC::Equal, c3, now_want);
            let b3 = self.b.ins().band_imm_s(before, 3);
            let b2 = self.b.ins().icmp_imm_s(IntCC::Equal, b3, before_want);
            let both = self.b.ins().band(a, b2);
            self.b.ins().uextend(I64, both)
        };
        self.b.ins().jump(merge, &[BlockArg::Value(r)]);
        self.start(merge);
        self.st(dst, res);
        self.join(join);
    }

    /// `Inst::SigAttr` `'event` of one element: its last event was in this cycle, from the
    /// kernel's event stamp; anything else through `TierHost::signal`.
    fn sig_event(&mut self, pc: u32, dst: Reg, sig: Reg) {
        if self.no_native() {
            return;
        }
        let (slow, join) = self.slow_signal(pc, 0);
        let sure = self
            .sig_known(sig)
            .is_some_and(|(sv, f)| sv.len == 1 && f.stamps);
        let (ent, off) = self.sig_entry(sig, Some(1), slow);
        let stamps = self.ent_ld(ent, SIG_STAMPS);
        if !sure {
            let has = self.b.ins().icmp_imm_s(IntCC::NotEqual, stamps, 0);
            self.guard(has, slow);
        }
        let first = self.ent_ld(ent, SIG_OFF);
        let elem = self.b.ins().iadd(first, off);
        let at = self.b.ins().ishl_imm_s(elem, 3);
        let sp = self.b.ins().iadd(stamps, at);
        let stamp = self.b.ins().load(I64, MemFlagsData::trusted(), sp, 0);
        let cycle = self.mem_ld(MEM_CYCLE);
        let e = self.b.ins().icmp(IntCC::Equal, stamp, cycle);
        let v = self.b.ins().uextend(I64, e);
        self.st(dst, v);
        self.join(join);
    }

    /// `Inst::SigRead` of `l` elements from the kernel's plane blocks of the signal whose entry is
    /// `ent` (`off` the first element in it), through `yavs_rt_planes`; `slow` when it offers
    /// none or has fewer elements (`sure`: the facts say it offers them). The builder ends in a
    /// block that jumps to `join`.
    #[allow(clippy::too_many_arguments)]
    fn sig_read_planes(
        &mut self,
        ent: Value,
        off: Value,
        l: Value,
        dst: Reg,
        slow: Block,
        join: Block,
        sure: bool,
    ) {
        let blocks = self.ent_ld(ent, SIG_PLANES);
        if !sure {
            let has = self.b.ins().icmp_imm_s(IntCC::NotEqual, blocks, 0);
            self.guard(has, slow);
            // A count and an offset are below 2^32 where the reference was made; checked, so the
            // sum below cannot wrap.
            let small =
                self.b
                    .ins()
                    .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, l, i64::from(u32::MAX));
            self.guard(small, slow);
        }
        let plen = self.ent_ld(ent, SIG_PLEN);
        if !sure {
            let used = self.b.ins().iadd(off, l);
            let fits = self
                .b
                .ins()
                .icmp(IntCC::UnsignedLessThanOrEqual, used, plen);
            self.guard(fits, slow);
        }
        let first = self.ent_ld(ent, SIG_OFF);
        let bit0 = self.b.ins().iadd(first, off);
        let nelem = self.b.ins().iadd(first, plen);
        let nelem = self.b.ins().iadd_imm_s(nelem, 63);
        let nblk = self.b.ins().ushr_imm_s(nelem, 6);
        let lb = self.b.ins().iadd_imm_s(l, 63);
        let lb = self.b.ins().ushr_imm_s(lb, 6);
        let bytes = self.b.ins().ishl_imm_s(lb, 5);
        let a = self.ld(dst);
        let pd = self.host(a, Some(dst), Op::C(0), Op::V(bytes), true, slow);
        self.b
            .ins()
            .call(self.imp.planes, &[blocks, nblk, bit0, l, pd]);
        self.b.ins().jump(join, &[]);
    }

    /// A `SigRead` of `l` (1 to 64, known) elements that lie in one word of each of the kernel's
    /// planes: four loads, no call (#766); else on to the codes in a new current block. `sure`:
    /// the facts say the signal offers its planes and has the elements.
    #[allow(clippy::too_many_arguments)]
    fn sig_read_word(
        &mut self,
        ent: Value,
        off: Value,
        l: i64,
        dst: Reg,
        slow: Block,
        join: Block,
        sure: bool,
    ) {
        // The codes are the rare form of a read this short (on the large designs nearly every
        // such read is in one plane word): out of line, so the word read falls through.
        let codes_at = self.b.create_block();
        self.b.set_cold_block(codes_at);
        let blocks = self.ent_ld(ent, SIG_PLANES);
        if !sure {
            let has = self.b.ins().icmp_imm_s(IntCC::NotEqual, blocks, 0);
            self.guard(has, codes_at);
            let plen = self.ent_ld(ent, SIG_PLEN);
            let used = self.b.ins().iadd_imm_s(off, l);
            let fits = self
                .b
                .ins()
                .icmp(IntCC::UnsignedLessThanOrEqual, used, plen);
            self.guard(fits, codes_at);
        }
        let first = self.ent_ld(ent, SIG_OFF);
        let bit0 = self.b.ins().iadd(first, off);
        let sh = self.b.ins().band_imm_s(bit0, 63);
        let end = self.b.ins().iadd_imm_s(sh, l);
        let one = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, end, 64);
        self.guard(one, codes_at);
        let w = self.b.ins().ushr_imm_s(bit0, 6);
        let w0 = self.b.ins().ishl_imm_s(w, 5);
        let at = self.b.ins().iadd(blocks, w0);
        let a = self.ld(dst);
        let pd = self.host(a, Some(dst), Op::C(0), Op::C(32), true, slow);
        let mask = (u64::MAX >> (64 - l)) as i64;
        for p in 0..4 {
            let v = self.b.ins().load(I64, MemFlagsData::trusted(), at, 8 * p);
            let v = self.b.ins().ushr(v, sh);
            let v = self.b.ins().band_imm_s(v, mask);
            self.b.ins().store(self.gf, v, pd, 8 * p);
        }
        self.b.ins().jump(join, &[]);
        self.start(codes_at);
        self.rare(0);
    }

    /// `Inst::SigRead`: up to 64 elements from the codes in place (a count known at compile time
    /// builds the planes eight codes at a time, else `yavs_rt_codes`), more from the kernel's
    /// plane blocks (`yavs_rt_planes`); anything else through `TierHost::signal`.
    fn sig_read(&mut self, pc: u32, dst: Reg, sig: Reg) {
        let known = self.kint(Reg(sig.0 + 1));
        // A slice's length is a guess: `sig_entry` tests it (the slow path where it fails).
        let known = known.or_else(|| self.slices.iter().find(|s| s.0 == sig).map(|s| s.1));
        if let Some(l) = known
            && !(0..=i64::from(u32::MAX)).contains(&l)
        {
            // (A native frame is materialised: the interpreter reads it, as `slow` does.)
            if self.nat.is_some() {
                self.deopt_here(pc);
            } else {
                self.signal(pc, 0);
            }
            return;
        }
        let (slow, join) = self.slow_signal(pc, 0);
        // A null reference (a port of zero width) reads nothing: only its signal is tested. (A
        // guessed length, `slices`, is tested like an unknown one.)
        let null_only = self.kint(Reg(sig.0 + 1)) == Some(0);
        if null_only || known.is_none_or(|l| l == 0) {
            let null = self.b.create_block();
            let go = (!null_only).then(|| self.b.create_block());
            if let Some(go) = go {
                let lv = self.ld(Reg(sig.0 + 1));
                let z = self.b.ins().icmp_imm_s(IntCC::Equal, lv, 0);
                self.branch(z, null, go);
            } else {
                self.b.ins().jump(null, &[]);
            }
            self.start(null);
            let v = self.ld(sig);
            let base = self.b.ins().ushr_imm_s(v, 32);
            let n = self.mem_ld(MEM_SIGTAB_LEN);
            let has = self.b.ins().icmp(IntCC::UnsignedLessThan, base, n);
            self.guard(has, slow);
            self.b.ins().jump(join, &[]);
            let Some(go) = go else {
                self.start(join);
                return;
            };
            self.start(go);
        }
        // The form of a reference of this length, when the facts say (`known` is constant then).
        let form = self
            .sig_known(sig)
            .filter(|(sv, _)| known == Some(sv.len))
            .map(|k| k.1);
        let sure = form.is_some_and(|f| f.planes);
        let (ent, off) = self.sig_entry(sig, known, slow);
        let lv = self.ld(Reg(sig.0 + 1));
        if known.is_some_and(|l| l > 64) {
            self.sig_read_planes(ent, off, lv, dst, slow, join, sure);
            self.start(join);
            return;
        }
        if let Some(l) = known
            && form.is_none_or(|f| f.planes)
        {
            self.sig_read_word(ent, off, l, dst, slow, join, sure);
        }
        // No codes: the planes, no test.
        if form.is_some_and(|f| !f.codes) {
            self.sig_read_planes(ent, off, lv, dst, slow, join, sure);
            self.start(join);
            return;
        }
        // Up to 64 elements from the codes, else (or without the codes) from the planes.
        let alt = self.b.create_block();
        if form.is_none() {
            let l1 = self.b.ins().iadd_imm_s(lv, -1);
            let small = self.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, l1, 64);
            self.guard(small, alt);
            let tl = self.ent_ld(ent, SIG_LEN);
            let used = self.b.ins().iadd(off, lv);
            let fits = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, used, tl);
            self.guard(fits, alt);
        }
        let groups = self.b.ins().iadd_imm_s(lv, 7);
        let groups = self.b.ins().ushr_imm_s(groups, 3);
        let gb = self.b.ins().ishl_imm_s(groups, 3);
        let end = self.b.ins().iadd(off, gb);
        let cap = self.ent_ld(ent, SIG_CAP);
        let in_cap = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, end, cap);
        self.guard(in_cap, alt);
        let codes = self.ent_ld(ent, SIG_CODES);
        let base = self.b.ins().iadd(codes, off);
        // (1 << l) - 1, all ones for 64.
        let ones = self.c64(-1);
        let c64v = self.c64(64);
        let sh = self.b.ins().isub(c64v, lv);
        let mask = self.b.ins().ushr(ones, sh);
        let a = self.ld(dst);
        let pd = self.host(a, Some(dst), Op::C(0), Op::C(32), true, slow);
        self.b.ins().call(self.imp.codes, &[base, groups, mask, pd]);
        self.b.ins().jump(join, &[]);
        self.start(alt);
        self.sig_read_planes(ent, off, lv, dst, slow, join, sure);
        self.start(join);
    }

    /// The word of the skip gate (`TierFrame::gate`), when a drive through `driver` can have a
    /// bit there and the compare is switched on.
    fn gate_for(&mut self, driver: u32) -> Option<Value> {
        (driver < 64).then(|| self.gate_word()).flatten()
    }

    /// The address of the skip gate, when the compare is switched on.
    fn gate_word(&mut self) -> Option<Value> {
        (self.nat.is_none() && inlcmp_mode() != InlCmp::Off).then(|| {
            self.b
                .ins()
                .load(I64, self.mf.with_readonly(), self.mem, MEM_GATE as i32)
        })
    }

    /// Goes on in a new block when bit `driver` of the gate word at `gate` is set, else to `other`.
    fn gate_test(&mut self, gate: Value, driver: u32, other: Block) {
        let w = self.b.ins().load(I64, MemFlagsData::trusted(), gate, 0);
        let t = self.b.ins().band_imm_s(w, 1i64 << driver);
        let cmp = self.b.create_block();
        self.b.ins().brif(t, cmp, &[], other, &[]);
        self.b.switch_to_block(cmp);
    }

    /// `yavs_rt_gather` or `yavs_rt_scatter` (`mem` first), then `done`: the deferred registers are
    /// stored for the interpreter but stay deferred, as a slow path's are, so the way that makes no
    /// call stores nothing.
    fn call_stored(&mut self, f: FuncRef, rest: &[Value], done: Block) {
        let rs = self.pend_live(self.pc);
        self.store_regs(&rs);
        let mut args = vec![self.mem];
        args.extend_from_slice(rest);
        let call = self.b.ins().call(f, &args);
        let r = self.b.inst_results(call)[0];
        let go = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, r, i64::from(GO as i32));
        self.b
            .ins()
            .brif(go, done, &[], self.exit, &[BlockArg::Value(r)]);
    }

    /// The `k`th [`yavs_interp::ImageCell`], on to `slow` unless it is for table `tab` and
    /// descriptor `desc`.
    fn cell_of(
        &mut self,
        k: usize,
        tab: yavs_ir::ConstId,
        desc: Option<Reg>,
        slow: Block,
    ) -> Value {
        type C = yavs_interp::ImageCell;
        let t = MemFlagsData::trusted();
        let cells = self.mem_ld(MEM_CELLS);
        let some = self.b.ins().icmp_imm_s(IntCC::NotEqual, cells, 0);
        self.guard(some, slow);
        let cell = self.b.ins().iadd_imm_s(cells, (k * size_of::<C>()) as i64);
        let at = self.b.ins().uload32(t, cell, offset_of!(C, tab) as i32);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, at, i64::from(tab.0));
        self.guard(is, slow);
        if let Some(desc) = desc {
            let want = self.b.ins().load(I64, t, cell, offset_of!(C, desc) as i32);
            let d = self.ld(desc);
            let is = self.b.ins().icmp(IntCC::Equal, want, d);
            self.guard(is, slow);
        }
        cell
    }

    /// One use of the cell made.
    fn image_used(&mut self, cell: Value, left: Value) {
        let left = self.b.ins().iadd_imm_s(left, -1);
        self.b.ins().istore32(
            MemFlagsData::trusted(),
            left,
            cell,
            offset_of!(yavs_interp::ImageCell, left) as i32,
        );
    }

    /// Whether the value type of leaf table `tab` has a descriptor, `None` for no table.
    fn tab_desc(prog: &Program, tab: yavs_ir::ConstId) -> Option<bool> {
        match prog.consts.get(tab) {
            Some(yavs_ir::ConstData::Bytes(t)) => yavs_ir::gather::entries(t)
                .and_then(|(ty, _)| yavs_ir::Ty::desc_size(&prog.types, ty))
                .map(|d| d != 0),
            _ => None,
        }
    }

    /// A whole `SigGather`: a copy of the record image of the machine's cell, and no call
    /// (`docs/decisions.md` "Record images in compiled code"); with no image, the leaves read in
    /// place when the plan is known now (`static_leaves`), else, with a plan the cell names,
    /// `yavs_rt_gather` ("Record drives in compiled code"). Anything else goes through
    /// `yavs_rt_signal`, which looks after the cell (and reviews an image compiled code copies).
    fn gather(&mut self, pc: u32, prog: &Program, dst: Reg, desc: Reg, tab: yavs_ir::ConstId) {
        type C = yavs_interp::ImageCell;
        let has = Self::tab_desc(prog, tab);
        let on = image_mode() != InlCmp::Off;
        let copy = on && image_inline() != Ok("noread");
        let direct = on && image_inline() != Ok("nodirect");
        let leaves = (direct && has == Some(false))
            .then(|| self.static_leaves(prog, tab))
            .flatten();
        let (Some(has), true) = (has, copy || direct) else {
            self.signal(pc, 0);
            return;
        };
        let (slow, join) = self.slow_signal(pc, 0);
        let t = MemFlagsData::trusted();
        let k = tab.0 as usize % yavs_interp::GATHER_CELLS;
        let cell = self.cell_of(k, tab, has.then_some(desc), slow);
        let size = self.b.ins().uload32(t, cell, offset_of!(C, size) as i32);
        let a = self.ld(dst);
        let p = self.host(a, Some(dst), Op::C(0), Op::V(size), true, slow);
        let image = self.b.ins().load(I64, t, cell, offset_of!(C, image) as i32);
        let (with, without, done) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.ins().brif(image, with, &[], without, &[]);
        self.b.switch_to_block(without);
        if let Some(plan) = &leaves {
            self.read_leaves(plan, p, slow);
            self.b.ins().jump(done, &[]);
        } else if direct {
            let d = self
                .b
                .ins()
                .load(I64, t, cell, offset_of!(C, direct) as i32);
            self.guard(d, slow);
            let pcv = self.c32(pc);
            self.call_stored(self.imp.gather, &[pcv, p, size, d], done);
        } else {
            self.b.ins().jump(slow, &[]);
        }
        self.b.switch_to_block(with);
        if copy {
            let left = self.b.ins().uload32(t, cell, offset_of!(C, left) as i32);
            let some = self.b.ins().icmp_imm_s(IntCC::NotEqual, left, 0);
            self.guard(some, slow);
            self.b.ins().call(self.imp.mov, &[p, image, size]);
            if image_mode() == InlCmp::Check {
                let (pcv, kept) = (self.c32(pc), self.c32(0));
                self.b
                    .ins()
                    .call(self.imp.image_check, &[self.mem, pcv, kept]);
            }
            self.image_used(cell, left);
            self.b.ins().jump(done, &[]);
        } else {
            self.b.ins().jump(slow, &[]);
        }
        self.b.switch_to_block(done);
        self.clear();
        self.join(join);
    }

    /// The plan of a whole `SigGather` compiled code reads in place, made when the code is (the
    /// caller checked that its type has no descriptor): a record of at most 8 logic vector leaves
    /// of 1 to 64 elements. `None` for any other.
    fn static_leaves(
        &self,
        prog: &Program,
        tab: yavs_ir::ConstId,
    ) -> Option<yavs_ir::gather::Plan> {
        let Some(yavs_ir::ConstData::Bytes(t)) = prog.consts.get(tab) else {
            return None;
        };
        let plan = yavs_ir::gather::plan(&prog.types, &prog.consts, t, &[]).ok()?;
        let fits = |l: &yavs_ir::gather::Leaf| {
            l.kind == yavs_ir::gather::LeafKind::LogicVec
                && (1..=64).contains(&l.len)
                && l.insts == 1
                && l.vsize == 32
                && l.sig <= self.sig_max
        };
        (self.nat.is_none()
            && self.sig_ok
            && plan.count == 1
            && plan.leaves.len() <= 8
            && plan.leaves.iter().all(fits))
        .then_some(plan)
    }

    /// The leaves of `plan` (`static_leaves`) read into the value at `p`, each from its signal's
    /// planes as a `SigRead` of it is (`sig_read_word`): no call, as reading the fields one by one.
    fn read_leaves(&mut self, plan: &yavs_ir::gather::Plan, p: Value, slow: Block) {
        let tab = self
            .b
            .ins()
            .load(I64, self.mf.with_readonly(), self.mem, MEM_SIGTAB as i32);
        let t = MemFlagsData::trusted();
        for l in &plan.leaves {
            let ent = self.b.ins().iadd_imm_s(tab, i64::from(l.sig) * SIG_ENT);
            let blocks = self.ent_ld(ent, SIG_PLANES);
            let has = self.b.ins().icmp_imm_s(IntCC::NotEqual, blocks, 0);
            let plen = self.ent_ld(ent, SIG_PLEN);
            let all =
                self.b
                    .ins()
                    .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, plen, i64::from(l.len));
            let first = self.ent_ld(ent, SIG_OFF);
            let sh = self.b.ins().band_imm_s(first, 63);
            let end = self.b.ins().iadd_imm_s(sh, i64::from(l.len));
            let one = self
                .b
                .ins()
                .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, end, 64);
            let ok = self.b.ins().band(has, all);
            let ok = self.b.ins().band(ok, one);
            self.guard(ok, slow);
            let w = self.b.ins().ushr_imm_s(first, 6);
            let w0 = self.b.ins().ishl_imm_s(w, 5);
            let at = self.b.ins().iadd(blocks, w0);
            let mask = (u64::MAX >> (64 - l.len)) as i64;
            for k in 0..4 {
                let v = self.b.ins().load(I64, t, at, 8 * k);
                let v = self.b.ins().ushr(v, sh);
                let v = self.b.ins().band_imm_s(v, mask);
                self.b.ins().store(self.gf, v, p, l.voff as i32 + 8 * k);
            }
        }
    }

    /// A whole zero-delay `SigScatter` through driver slot `driver`: the value against the record
    /// image of the machine's cell, and on a hit no call (`docs/decisions.md` "Record images in
    /// compiled code"); with no image but a plan that compares no more, `yavs_rt_scatter`
    /// ("Record drives in compiled code"). Anything else goes through `yavs_rt_signal`, which
    /// compares again and looks after the cell.
    #[allow(clippy::too_many_arguments)]
    fn scatter(
        &mut self,
        pc: u32,
        prog: &Program,
        driver: u32,
        src: Reg,
        desc: Reg,
        tab: yavs_ir::ConstId,
        after: Option<Reg>,
        mode: yavs_ir::DriveMode,
    ) {
        type C = yavs_interp::ImageCell;
        let now = after.is_some_and(|a| {
            let v = self.ld(a);
            self.const_of(v) == Some(0)
        });
        let has = Self::tab_desc(prog, tab);
        let on = now && image_mode() != InlCmp::Off;
        let cmp = on && image_inline() != Ok("nodrive");
        let direct = on && image_inline() != Ok("nodirect");
        let (Some(has), true) = (has, cmp || direct) else {
            self.signal(pc, 0);
            return;
        };
        let (slow, join) = self.slow_signal(pc, 0);
        let t = MemFlagsData::trusted();
        let k = yavs_interp::GATHER_CELLS + driver as usize;
        let cell = self.cell_of(k, tab, has.then_some(desc), slow);
        let size = self.b.ins().uload32(t, cell, offset_of!(C, size) as i32);
        let a = self.ld(src);
        let p = self.host(a, Some(src), Op::C(0), Op::V(size), false, slow);
        let image = self.b.ins().load(I64, t, cell, offset_of!(C, image) as i32);
        let (with, without, done) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.ins().brif(image, with, &[], without, &[]);
        self.b.switch_to_block(without);
        if direct {
            let d = self
                .b
                .ins()
                .load(I64, t, cell, offset_of!(C, direct) as i32);
            self.guard(d, slow);
            let (pcv, drv) = (self.c32(pc), self.c32(driver));
            let inertial = i64::from(mode == yavs_ir::DriveMode::Inertial);
            let lf = self.b.ins().bor_imm_s(size, inertial << 32);
            self.call_stored(self.imp.scatter, &[pcv, drv, p, lf, d], done);
        } else {
            self.b.ins().jump(slow, &[]);
        }
        self.b.switch_to_block(with);
        if cmp {
            let left = self.b.ins().uload32(t, cell, offset_of!(C, left) as i32);
            let some = self.b.ins().icmp_imm_s(IntCC::NotEqual, left, 0);
            self.guard(some, slow);
            let g = self.mem_ld(MEM_GATE);
            let word = self.b.ins().load(I64, t, g, 8);
            let mask = self.b.ins().load(I64, t, cell, offset_of!(C, mask) as i32);
            let open = self.b.ins().band(word, mask);
            let open = self.b.ins().icmp_imm_s(IntCC::NotEqual, open, 0);
            self.guard(open, slow);
            let call = self.b.ins().call(self.imp.memeq, &[p, image, size]);
            let same = self.b.inst_results(call)[0];
            // A miss: the runs compared and driven by the cell's plan, with no host.
            if direct && image_inline() != Ok("nomiss") {
                let (hit, miss) = (self.b.create_block(), self.b.create_block());
                self.b.ins().brif(same, hit, &[], miss, &[]);
                self.b.switch_to_block(miss);
                let d = self
                    .b
                    .ins()
                    .load(I64, t, cell, offset_of!(C, direct) as i32);
                self.guard(d, slow);
                let (pcv, drv) = (self.c32(pc), self.c32(driver));
                let inertial = i64::from(mode == yavs_ir::DriveMode::Inertial);
                let lf = self.b.ins().bor_imm_s(size, inertial << 32);
                self.call_stored(self.imp.scatter_cmp, &[pcv, drv, p, lf, cell], done);
                self.b.switch_to_block(hit);
            } else {
                self.guard(same, slow);
            }
            if image_mode() == InlCmp::Check {
                let pcv = self.c32(pc);
                let kept = match self.batch {
                    Some(bt) => self.b.use_var(bt.count),
                    None => self.c32(0),
                };
                self.b
                    .ins()
                    .call(self.imp.image_check, &[self.mem, pcv, kept]);
            }
            self.image_used(cell, left);
            let one = self.c64(1);
            self.b.ins().store(t, one, self.mem, MEM_SKIPPED as i32);
            self.b.ins().jump(done, &[]);
        } else {
            self.b.ins().jump(slow, &[]);
        }
        self.b.switch_to_block(done);
        self.clear();
        self.join(join);
    }

    /// A zero-delay `SigScatter` of a part of a record signal through driver slot `driver`: with
    /// a plan the cell names (`ImageCell::part`), `yavs_rt_scatter_part`, else `yavs_rt_signal`.
    #[allow(clippy::too_many_arguments)]
    fn scatter_part(
        &mut self,
        pc: u32,
        prog: &Program,
        driver: u32,
        src: Reg,
        desc: Reg,
        tab: yavs_ir::ConstId,
        [after, first, outer]: [Reg; 3],
        mode: yavs_ir::DriveMode,
    ) {
        type C = yavs_interp::ImageCell;
        let a = self.ld(after);
        let now = self.const_of(a) == Some(0);
        let has = Self::tab_desc(prog, tab);
        let on =
            image_mode() != InlCmp::Off && !matches!(image_inline(), Ok("nodirect" | "nopart"));
        let (Some(has), true, true) = (has, now, on) else {
            self.signal(pc, 0);
            return;
        };
        let (slow, join) = self.slow_signal(pc, 0);
        let t = MemFlagsData::trusted();
        let k = yavs_interp::GATHER_CELLS + driver as usize;
        let cell = self.cell_of(k, tab, has.then_some(desc), slow);
        let d = self.b.ins().load(I64, t, cell, offset_of!(C, part) as i32);
        self.guard(d, slow);
        let size = self.b.ins().uload32(t, cell, offset_of!(C, size) as i32);
        let s = self.ld(src);
        let p = self.host(s, Some(src), Op::C(0), Op::V(size), false, slow);
        let (fv, ov) = (self.ld(first), self.ld(outer));
        let done = self.b.create_block();
        let (pcv, drv) = (self.c32(pc), self.c32(driver));
        let inertial = i64::from(mode == yavs_ir::DriveMode::Inertial);
        let lf = self.b.ins().bor_imm_s(size, inertial << 32);
        self.call_stored(self.imp.scatter_part, &[pcv, drv, p, lf, d, fv, ov], done);
        self.b.switch_to_block(done);
        self.clear();
        self.join(join);
    }

    /// The compiled skip itself: the kernel hears of it when the code is left.
    fn gate_hit(&mut self, pc: u32, driver: u32, target: Reg, value: Value, form: i64) {
        if inlcmp_mode() == InlCmp::Check {
            let (pcv, drv) = (self.c32(pc), self.c32(driver));
            let (lo, len) = (self.ld(target), self.ld(Reg(target.0 + 1)));
            let f = self.c64(form);
            let (entries, kept) = match self.batch {
                Some(bt) => (
                    self.b.ins().stack_addr(I64, bt.entries, 0),
                    self.b.use_var(bt.count),
                ),
                None => (self.c64(0), self.c32(0)),
            };
            let args = [self.mem, pcv, drv, lo, len, value, f, entries, kept];
            self.b.ins().call(self.imp.gate_check, &args);
        }
        let one = self.c64(1);
        self.b
            .ins()
            .store(MemFlagsData::trusted(), one, self.mem, MEM_SKIPPED as i32);
    }

    /// Whether the logic code `code` is what element `sv.off` of the signal holds, by the facts
    /// `f` (one element: its codes, else its planes).
    fn cur_is_code(&mut self, sv: SigConst, f: yavs_ir::SigFact, code: Value) -> Value {
        let tab = self
            .b
            .ins()
            .load(I64, self.mf.with_readonly(), self.mem, MEM_SIGTAB as i32);
        let at = i64::from(sv.sig) * SIG_ENT;
        let ero = MemFlagsData::trusted().with_readonly();
        let field = |g: &mut Self, k: i64| g.b.ins().load(I64, ero, tab, (at + k) as i32);
        let cur = if f.codes {
            let codes = field(self, SIG_CODES);
            if sv.run {
                let o = self.sv_off(sv);
                let p = self.b.ins().iadd(codes, o);
                self.b.ins().uload8(I64, MemFlagsData::trusted(), p, 0)
            } else {
                self.b
                    .ins()
                    .uload8(I64, MemFlagsData::trusted(), codes, sv.off as i32)
            }
        } else {
            let first = field(self, SIG_OFF);
            let o = self.sv_off(sv);
            let e = self.b.ins().iadd(first, o);
            let blocks = field(self, SIG_PLANES);
            self.plane_code(blocks, e)
        };
        self.b.ins().icmp(IntCC::Equal, cur, code)
    }

    /// Whether the waveform element at `w` has delay zero and is what the elements of `sv` hold:
    /// nonzero when not. A run of elements across two plane words goes to `other`.
    fn cur_differs(&mut self, sv: SigConst, f: yavs_ir::SigFact, w: Value, other: Block) -> Value {
        let delay = self.b.ins().load(I64, self.gf, w, 0);
        self.value_differs(sv, f, delay, w, 8, other)
    }

    /// `cur_differs` of the `delay` and the value at `at` bytes into `w`.
    fn value_differs(
        &mut self,
        sv: SigConst,
        f: yavs_ir::SigFact,
        delay: Value,
        w: Value,
        at: i32,
        other: Block,
    ) -> Value {
        let tab = self
            .b
            .ins()
            .load(I64, self.mf.with_readonly(), self.mem, MEM_SIGTAB as i32);
        let at_sig = i64::from(sv.sig) * SIG_ENT;
        let ero = MemFlagsData::trusted().with_readonly();
        // The signal's bytes are the kernel's (a call changes them); `w` is guest memory, which
        // compiled code writes in the guest region, so its loads are in that region too.
        let (t, gm) = (MemFlagsData::trusted(), self.gf);
        let field = |g: &mut Self, k: i64| g.b.ins().load(I64, ero, tab, (at_sig + k) as i32);
        let first = field(self, SIG_OFF);
        let o = self.sv_off(sv);
        let e = self.b.ins().iadd(first, o);
        if f.es != 0 {
            let data = field(self, SIG_BYTES);
            let off = self.b.ins().imul_imm_s(e, i64::from(f.es));
            let p = self.b.ins().iadd(data, off);
            let (a, b) = match f.es {
                1 => (
                    self.b.ins().uload8(I64, t, p, 0),
                    self.b.ins().uload8(I64, gm, w, at),
                ),
                2 => (
                    self.b.ins().uload16(I64, t, p, 0),
                    self.b.ins().uload16(I64, gm, w, at),
                ),
                4 => (
                    self.b.ins().uload32(t, p, 0),
                    self.b.ins().uload32(gm, w, at),
                ),
                _ => (
                    self.b.ins().load(I64, t, p, 0),
                    self.b.ins().load(I64, gm, w, at),
                ),
            };
            let x = self.b.ins().bxor(a, b);
            return self.b.ins().bor(x, delay);
        }
        let sh = self.b.ins().band_imm_s(e, 63);
        let fits = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, sh, 64 - sv.len);
        let next = self.b.create_block();
        self.b.ins().brif(fits, next, &[], other, &[]);
        self.b.switch_to_block(next);
        let blocks = field(self, SIG_PLANES);
        let blk = self.b.ins().ushr_imm_s(e, 6);
        let off = self.b.ins().ishl_imm_s(blk, 5);
        let pb = self.b.ins().iadd(blocks, off);
        let mut acc = self.c64(0);
        for k in 0..4 {
            let c = self.b.ins().load(I64, t, pb, 8 * k);
            let v = self.b.ins().load(I64, gm, w, at + 8 * k);
            let v = self.b.ins().ishl(v, sh);
            let x = self.b.ins().bxor(c, v);
            acc = self.b.ins().bor(acc, x);
        }
        let mask = self.c64(low_bits(sv.len as u64) as i64);
        let mask = self.b.ins().ishl(mask, sh);
        let d = self.b.ins().band(acc, mask);
        self.b.ins().bor(d, delay)
    }

    /// `value_differs` at delay zero for the `len` logic elements of reference `sig` (registers
    /// `sig`, `sig + 1`) whose form no fact gives: on to `other` unless `len` is 1 to 64 and the
    /// table entry offers the planes and holds the elements in one plane word.
    fn value_differs_dyn(&mut self, sig: Reg, len: Value, w: Value, other: Block) -> Value {
        let (ent, off) = self.sig_entry(sig, None, other);
        let kl = self.const_of(len);
        if !kl.is_some_and(|k| (1..=64).contains(&k)) {
            let l1 = self.b.ins().iadd_imm_s(len, -1);
            let small = self.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, l1, 64);
            self.guard(small, other);
        }
        let blocks = self.ent_ld(ent, SIG_PLANES);
        let has = self.b.ins().icmp_imm_s(IntCC::NotEqual, blocks, 0);
        self.guard(has, other);
        // (`off` is below 2^32 and `len` at most 64: no wrap.)
        let plen = self.ent_ld(ent, SIG_PLEN);
        let used = self.b.ins().iadd(off, len);
        let inside = self
            .b
            .ins()
            .icmp(IntCC::UnsignedLessThanOrEqual, used, plen);
        self.guard(inside, other);
        let first = self.ent_ld(ent, SIG_OFF);
        let e = self.b.ins().iadd(first, off);
        let sh = self.b.ins().band_imm_s(e, 63);
        let end = self.b.ins().iadd(sh, len);
        let fits = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, end, 64);
        self.guard(fits, other);
        let blk = self.b.ins().ushr_imm_s(e, 6);
        let at = self.b.ins().ishl_imm_s(blk, 5);
        let pb = self.b.ins().iadd(blocks, at);
        let (t, gm) = (MemFlagsData::trusted(), self.gf);
        let mut acc = self.c64(0);
        for k in 0..4 {
            let c = self.b.ins().load(I64, t, pb, 8 * k);
            let v = self.b.ins().load(I64, gm, w, 8 * k);
            let v = self.b.ins().ishl(v, sh);
            let x = self.b.ins().bxor(c, v);
            acc = self.b.ins().bor(acc, x);
        }
        let mask = match kl {
            Some(k) => self.c64(low_bits(k as u64) as i64),
            None => {
                // (1 << len) - 1 for len 1 to 64: all ones shifted right by 64 - len.
                let ones = self.c64(-1);
                let c64v = self.c64(64);
                let r = self.b.ins().isub(c64v, len);
                self.b.ins().ushr(ones, r)
            }
        };
        let mask = self.b.ins().ishl(mask, sh);
        self.b.ins().band(acc, mask)
    }

    /// A `Drive` of one waveform element to a single-range target through `yavs_rt_drive`
    /// (`TierHost::drive_block`: at most 64 logic elements assigned from the element's first
    /// plane block, a wider one a block of planes per 64, or one cell of an integer, enumeration
    /// or real signal); the instruction through `yavs_rt_signal` unless `n` is 1 and the bytes of
    /// the waveform are in memory compiled code reaches.
    fn drive_block(
        &mut self,
        pc: u32,
        driver: Result<u32, Reg>,
        target: Reg,
        wave: Reg,
        n: Reg,
        mode: yavs_ir::DriveMode,
    ) {
        // (A copy whose facts say the target's form has its own, constant, call below.)
        if self.sig_known(target).is_none() && self.drive_thin(pc, driver, target, wave, n, mode) {
            return;
        }
        let (slow, join) = self.slow_signal(pc, 0);
        let nv = self.ld(n);
        let one = self.b.ins().icmp_imm_s(IntCC::Equal, nv, 1);
        self.guard(one, slow);
        // A slot register: the driver index of the process (a `DriveSlot`).
        let drv = match driver {
            Ok(d) => self.c32(d),
            Err(slot) => {
                let v = self.ld(slot);
                let fits =
                    self.b
                        .ins()
                        .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, v, i64::from(u32::MAX));
                self.guard(fits, slow);
                self.b.ins().ireduce(I32, v)
            }
        };
        // A waveform element of 16 bytes (time and cell) for a signal of integer, enumeration or
        // real elements, 40 (time and the first plane block) for a logic one, 8 and a block of
        // planes per 64 elements beyond 64.
        if let Some((sv, f)) = self.sig_known(target) {
            let (bytes, wide) = (f.es != 0, sv.len > 64);
            let want = if bytes {
                16
            } else if wide {
                (sv.len + 63) / 64 * 32 + 8
            } else {
                40
            };
            let a = self.ld(wave);
            let w = self.host(a, Some(wave), Op::C(0), Op::C(want as u64), false, slow);
            let kind = if bytes {
                2
            } else if wide {
                4
            } else {
                0
            };
            let flags = self.c32(kind | u32::from(mode == yavs_ir::DriveMode::Inertial));
            let (lo, len) = (self.ld(target), self.ld(Reg(target.0 + 1)));
            let pcv = self.c32(pc);
            // The value the signal holds already: no call at all (`TierFrame::gate`).
            let es = f.es;
            let test = driver.ok().filter(|_| {
                !wide
                    && (if es != 0 {
                        sv.len == 1 && matches!(es, 1 | 2 | 4 | 8)
                    } else {
                        f.planes
                    })
            });
            let gate = test.and_then(|d| self.gate_for(d).map(|g| (d, g)));
            let Some((d, gate)) = gate else {
                self.call_go(self.imp.drive, &[pcv, drv, lo, len, w, flags], false);
                self.join(join);
                return;
            };
            // (What `call_go` stores: the way past the call must have it stored too.)
            self.spill(self.pc);
            let (call, after) = (self.b.create_block(), self.b.create_block());
            self.gate_test(gate, d, call);
            let x = self.cur_differs(sv, f, w, call);
            let hit = self.b.create_block();
            self.b.ins().brif(x, call, &[], hit, &[]);
            self.b.switch_to_block(hit);
            self.gate_hit(pc, d, target, w, if es != 0 { 2 } else { 1 });
            self.b.ins().jump(after, &[]);
            self.b.switch_to_block(call);
            self.call_go(self.imp.drive, &[pcv, drv, lo, len, w, flags], false);
            self.b.ins().jump(after, &[]);
            self.b.switch_to_block(after);
            self.clear();
            self.join(join);
            return;
        }
        let (ent, _) = self.sig_entry(target, None, slow);
        let es = self.ent_ld(ent, SIG_ES);
        let bytes = self.b.ins().icmp_imm_s(IntCC::NotEqual, es, 0);
        let len = self.ld(Reg(target.0 + 1));
        let wide = self.b.ins().icmp_imm_s(IntCC::UnsignedGreaterThan, len, 64);
        let small =
            self.b
                .ins()
                .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, len, i64::from(u32::MAX));
        self.guard(small, slow);
        let blocks = self.b.ins().iadd_imm_s(len, 63);
        let blocks = self.b.ins().ushr_imm_s(blocks, 6);
        let wb = self.b.ins().ishl_imm_s(blocks, 5);
        let wide_bytes = self.b.ins().iadd_imm_s(wb, 8);
        let c40 = self.c64(40);
        let logic = self.b.ins().select(wide, wide_bytes, c40);
        let c16 = self.c64(16);
        let want = self.b.ins().select(bytes, c16, logic);
        let a = self.ld(wave);
        let w = self.host(a, Some(wave), Op::C(0), Op::V(want), false, slow);
        let (c2, c0, c4, cm) = (
            self.c32(2),
            self.c32(0),
            self.c32(4),
            self.c32(u32::from(mode == yavs_ir::DriveMode::Inertial)),
        );
        let b2 = self.b.ins().select(bytes, c2, c0);
        let nb = self.b.ins().bxor_imm_s(bytes, 1);
        let wnb = self.b.ins().band(wide, nb);
        let w4 = self.b.ins().select(wnb, c4, c0);
        let fl = self.b.ins().bor(b2, w4);
        let flags = self.b.ins().bor(fl, cm);
        let (lo, len) = (self.ld(target), self.ld(Reg(target.0 + 1)));
        if self.nat.is_some() {
            // A native frame: the kernel straight or the host's answer, else the materialised
            // frames, whose interpreter runs the `Drive` (and reports its error).
            let call = self.b.ins().call(
                self.imp.drive_nat,
                &[self.env, self.mem, drv, lo, len, w, flags],
            );
            let r = self.b.inst_results(call)[0];
            let done = self.b.ins().icmp_imm_s(IntCC::NotEqual, r, 0);
            self.guard(done, slow);
            self.join(join);
            return;
        }
        let pcv = self.c32(pc);
        self.call_go(self.imp.drive, &[pcv, drv, lo, len, w, flags], false);
        self.join(join);
    }

    /// A `Drive` of one waveform element at a constant reference of 1 to 64 elements of a
    /// signal the entry's table test covers, the waveform in the frame (16 bytes at least inside
    /// it) or in the temporary area: `yavs_rt_drive_f` gets the handle, the count and the
    /// waveform's address with the bytes it may read, and finds the target's form itself, so the
    /// call site checks and computes nothing of it. False, nothing generated, for any other
    /// `Drive`.
    fn drive_thin(
        &mut self,
        pc: u32,
        driver: Result<u32, Reg>,
        target: Reg,
        wave: Reg,
        n: Reg,
        mode: yavs_ir::DriveMode,
    ) -> bool {
        let temp = matches!(self.known.get(wave.0 as usize), Some(Some(Known::Temp)));
        let (Ok(driver), Some(1)) = (driver, self.kint(n)) else {
            return false;
        };
        let frame = self.frame_of(wave);
        if self.nat.is_some() || !self.sig_ok || (frame.is_none() && !temp) {
            return false;
        }
        // The bytes from a frame waveform to the end of its composite variable or of the frame.
        let fixed = frame.map(|o| {
            let end = self
                .objs
                .iter()
                .find(|&&(s, e)| u64::from(s) <= o && o < u64::from(e))
                .map_or(self.frame_len, |&(_, e)| u64::from(e));
            (o, end.saturating_sub(o))
        });
        let (lo, len) = (self.ld(target), self.ld(Reg(target.0 + 1)));
        let (Some(l), Some(k)) = (self.const_of(lo), self.const_of(len)) else {
            return false;
        };
        if fixed.is_some_and(|f| f.1 < 16)
            || !(1..=64).contains(&k)
            || (l as u64 >> 32) > u64::from(self.sig_max)
        {
            return false;
        }
        let inertial = i64::from(mode == yavs_ir::DriveMode::Inertial);
        let (pcv, drv) = (self.c32(pc), self.c32(driver));
        let (w, lf, join) = match fixed {
            Some((o, avail)) => {
                let slots = self.slots();
                let w = self.b.ins().iadd_imm_s(slots, o as i64);
                let lf = self.c64(k | inertial << 32 | (avail.min(40) as i64) << 33);
                (w, lf, None)
            }
            None => {
                // The temporary area: the waveform starts inside it, the callee gets the rest.
                let (slow, join) = self.slow_signal(pc, 0);
                let a = self.ld(wave);
                let off = self.lo32(a);
                let tl = self.mem_ld(MEM_TEMP_LEN);
                let inside = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, off, tl);
                self.guard(inside, slow);
                let avail = self.b.ins().isub(tl, off);
                let avail = self.b.ins().ishl_imm_s(avail, 33);
                let lf = self.b.ins().bor_imm_s(avail, k | inertial << 32);
                let base = self.mem_ld(MEM_TEMP);
                (self.b.ins().iadd(base, off), lf, Some(join))
            }
        };
        self.call_go(self.imp.drive_f, &[pcv, drv, lo, w, lf], false);
        if let Some(join) = join {
            self.join(join);
        }
        true
    }

    /// `yavs_rt_drive_flush` of the `n` kept entries.
    fn flush_call(&mut self, n: Value) -> Value {
        let bt = self.batch.expect("batch");
        let e = self.b.ins().stack_addr(I64, bt.entries, 0);
        let c = self
            .b
            .ins()
            .call(self.imp.drive_flush, &[self.env, self.mem, e, n]);
        self.b.inst_results(c)[0]
    }

    /// Hand over the kept scalar drives before the instruction being generated, when there are
    /// some; a refused one leaves the function.
    fn batch_flush(&mut self) {
        let bt = self.batch.expect("batch");
        let n = self.b.use_var(bt.count);
        let (fl, cont) = (self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(fl);
        self.brif_split(n, fl, cont);
        self.b.switch_to_block(fl);
        let r = self.flush_call(n);
        let go = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, r, i64::from(GO as i32));
        self.b
            .ins()
            .brif(go, cont, &[], self.exit, &[BlockArg::Value(r)]);
        self.b.switch_to_block(cont);
        let zero = self.b.ins().iconst(I32, 0);
        self.b.def_var(bt.count, zero);
    }

    /// The `Drive` of a scalar logic assignment without a delay (`batched_drives`): kept in
    /// `Batch::entries` when it is a plain logic element of a signal the kernel offers
    /// (`TierSig::codes` or `planes`) and there is room, else handed over at once, after the ones
    /// kept before it.
    fn drive_kept(&mut self, pc: u32, s: &yavs_interp::ScalarDrive) {
        let bt = self.batch.expect("batch");
        let (v, l, code) = (
            self.ld(s.target),
            self.ld(Reg(s.target.0 + 1)),
            self.ld(s.value),
        );
        // The facts say it is one element of a signal the kernel offers: only the code to test.
        let known = self
            .sig_known(s.target)
            .filter(|(sv, f)| sv.len == 1 && (f.codes || f.planes));
        let sure = known.is_some();
        let join = self.b.create_block();
        // The value the signal holds already: nothing to keep (`TierFrame::gate`). A drive kept
        // for later closes the gate first when its bit is open: the kernel does not see it yet,
        // and another of the machine's drivers may name the same kernel driver. A closed bit needs
        // nothing: all the bits of its kernel driver are closed (`Ctx::gate_init`).
        let gate = self.gate_word();
        let tested = if let (Some((sv, f)), Some(g), true) = (known, gate, s.driver < 64) {
            let rest = self.b.create_block();
            self.gate_test(g, s.driver, rest);
            let same = self.cur_is_code(sv, f, code);
            let (hit, miss) = (self.b.create_block(), self.b.create_block());
            self.b.ins().brif(same, hit, &[], miss, &[]);
            self.b.switch_to_block(hit);
            self.gate_hit(pc, s.driver, s.target, code, 0);
            self.b.ins().jump(join, &[]);
            self.b.switch_to_block(miss);
            let zero = self.c64(0);
            self.b.ins().store(MemFlagsData::trusted(), zero, g, 0);
            self.b.ins().jump(rest, &[]);
            self.b.switch_to_block(rest);
            true
        } else {
            false
        };
        let small = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, code, 8);
        let ok = if sure {
            small
        } else {
            let base = self.b.ins().ushr_imm_s(v, 32);
            let n = self.mem_ld(MEM_SIGTAB_LEN);
            let has = self.b.ins().icmp(IntCC::UnsignedLessThan, base, n);
            let one = self.b.ins().icmp_imm_s(IntCC::Equal, l, 1);
            let ok = self.b.ins().band(has, one);
            self.b.ins().band(ok, small)
        };
        let (chk, slow, fast) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.set_cold_block(slow);
        self.brif_split(ok, chk, slow);
        self.b.switch_to_block(chk);
        let k = self.b.use_var(bt.count);
        let room =
            self.b
                .ins()
                .icmp_imm_s(IntCC::UnsignedLessThan, k, yavs_interp::DRIVE_BATCH as i64);
        let fits = if sure {
            room
        } else {
            let base = self.b.ins().ushr_imm_s(v, 32);
            let tab = self.mem_ld(MEM_SIGTAB);
            let at = self.b.ins().imul_imm_s(base, SIG_ENT);
            let ent = self.b.ins().iadd(tab, at);
            let codes = self.ent_ld(ent, SIG_CODES);
            let planes = self.ent_ld(ent, SIG_PLANES);
            let logic = self.b.ins().bor(codes, planes);
            let isl = self.b.ins().icmp_imm_s(IntCC::NotEqual, logic, 0);
            self.b.ins().band(isl, room)
        };
        self.brif_split(fits, fast, slow);
        // Slow: what was kept, then this one alone.
        self.b.switch_to_block(slow);
        self.batch_flush();
        self.drive_bit(pc, s);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(fast);
        if !tested && let Some(g) = gate {
            let zero = self.c64(0);
            self.b.ins().store(MemFlagsData::trusted(), zero, g, 0);
        }
        let e = self.b.ins().stack_addr(I64, bt.entries, 0);
        let kx = self.b.ins().uextend(I64, k);
        let off = self.b.ins().imul_imm_s(kx, 16);
        let p = self.b.ins().iadd(e, off);
        self.b.ins().store(MemFlagsData::trusted(), v, p, 0);
        let info = u64::from(s.driver) | u64::from(s.inertial) << 24 | u64::from(pc) << 32;
        let w = self.b.ins().ishl_imm_s(code, 16);
        let w = self.b.ins().bor_imm_s(w, info as i64);
        self.b.ins().store(MemFlagsData::trusted(), w, p, 8);
        let k1 = self.b.ins().iadd_imm_s(k, 1);
        self.b.def_var(bt.count, k1);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(join);
        self.clear();
    }

    /// The `Drive` of a scalar logic assignment the interpreter fuses
    /// (`yavs_interp::ScalarDrive`): the waveform is never made, the delay and the code go to the
    /// kernel in registers.
    fn drive_bit(&mut self, pc: u32, s: &yavs_interp::ScalarDrive) {
        if self.no_native() {
            return;
        }
        let v = self.ld(s.value);
        let code = if s.inertial {
            self.b.ins().bor_imm_s(v, 0x100)
        } else {
            v
        };
        let (pcv, drv) = (self.c32(pc), self.c32(s.driver));
        let (lo, len, time) = (
            self.ld(s.target),
            self.ld(Reg(s.target.0 + 1)),
            self.ld(s.time),
        );
        // At zero delay, the value the signal holds already: no call at all (`TierFrame::gate`).
        let known = self
            .sig_known(s.target)
            .filter(|(sv, f)| sv.len == 1 && (f.codes || f.planes));
        let gate = self.gate_for(s.driver);
        let (Some((sv, f)), Some(g), Some(0)) = (known, gate, self.const_of(time)) else {
            self.call_go(self.imp.drive_bit, &[pcv, drv, lo, len, time, code], true);
            return;
        };
        // (What `call_go` stores: the way past the call must have it stored too.)
        self.spill(self.pc);
        let (call, after, hit) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.gate_test(g, s.driver, call);
        let same = self.cur_is_code(sv, f, v);
        self.b.ins().brif(same, hit, &[], call, &[]);
        self.b.switch_to_block(hit);
        self.gate_hit(pc, s.driver, s.target, v, 0);
        self.b.ins().jump(after, &[]);
        self.b.switch_to_block(call);
        self.call_go(self.imp.drive_bit, &[pcv, drv, lo, len, time, code], true);
        self.b.ins().jump(after, &[]);
        self.b.switch_to_block(after);
        self.clear();
    }

    /// Copy `n` bytes (a multiple of 8, up to 64) from `ps` to `pd` in words, all loads before
    /// the stores, so overlapping ranges copy as `memmove` does.
    fn copy_words(&mut self, pd: Value, ps: Value, n: u64) {
        let words: Vec<Value> = (0..n / 8)
            .map(|k| self.b.ins().load(I64, self.gf, ps, k as i32 * 8))
            .collect();
        // Pairs of words are stored as 16 bytes, so a reader's 16-byte load of a pair (the plane
        // block of a waveform element) is forwarded from one store.
        let mut parts: Vec<(i32, Value)> = Vec::new();
        for (k, pair) in words.chunks(2).enumerate() {
            let at = k as i32 * 16;
            match *pair {
                [lo, hi] => {
                    let v = self.b.ins().scalar_to_vector(types::I64X2, lo);
                    parts.push((at, self.b.ins().insertlane(v, hi, 1)));
                }
                [w] => parts.push((at, w)),
                _ => {}
            }
        }
        for (at, v) in parts {
            self.b.ins().store(self.gf, v, pd, at);
        }
    }

    /// The `Drive` of a fused whole-value assignment (`yavs_interp::FusedCopy`), whose `Zero` and
    /// `Copy` were not made: the kernel takes the value where it is (`yavs_rt_drive_src`), else
    /// the waveform is made here and driven as usual. An address the interpreter must look at
    /// leaves at the `Copy`, where the interpreter's fused op makes the waveform itself.
    fn drive_copy(&mut self, f: &Func, c: &yavs_interp::FusedCopy) -> Result<(), String> {
        let at = |p: u32| f.code.get(p as usize).copied();
        let (
            Some(Inst::Zero { addr, bytes: zb }),
            Some(Inst::Copy { src, bytes, .. }),
            Some(Inst::Drive {
                driver,
                target: Some(t),
                wave,
                n,
                mode,
                reject: None,
            }),
        ) = (at(c.zero), at(c.copy), at(c.drive))
        else {
            return Err(format!("fused drive at pc {} without its parts", c.drive));
        };
        let pc = c.drive;
        let (make, done, out) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.set_cold_block(make);
        self.b.set_cold_block(out);
        // (A byte signal is never the kernel's here: straight to the waveform.)
        let known = self.sig_known(t);
        let nb = self
            .kint(bytes)
            .filter(|&k| k > 0 && known.is_none_or(|(_, f)| f.es == 0));
        if let Some(nb) = nb {
            // (What `call_go` stores: the ways past the call must have it stored too.)
            self.spill(self.pc);
            let sa = self.ld(src);
            let ps = self.host(sa, Some(src), Op::C(0), Op::C(nb as u64), false, make);
            // (Loaded here: the compare below loads in blocks the call does not always follow.)
            let (drv, lo, len, nv) = (
                self.c32(driver),
                self.ld(t),
                self.ld(Reg(t.0 + 1)),
                self.c64(nb),
            );
            // The value the signal holds already: no call at all (`TierFrame::gate`).
            if let Some((sv, f)) = known
                && sv.len <= 64
                && f.planes
                && let Some(g) = self.gate_for(driver)
            {
                let call = self.b.create_block();
                self.gate_test(g, driver, call);
                let zero = self.c64(0);
                let x = self.value_differs(sv, f, zero, ps, 0, call);
                let hit = self.b.create_block();
                self.b.ins().brif(x, call, &[], hit, &[]);
                self.b.switch_to_block(hit);
                let w = self.b.ins().iadd_imm_s(ps, -8);
                self.gate_hit(pc, driver, t, w, 1);
                self.b.ins().jump(done, &[]);
                self.b.switch_to_block(call);
            } else if known.is_none()
                && nb == 32
                && let Some(g) = self.gate_for(driver)
            {
                // Shared code (no facts) or a reference made at run time: the same compare after
                // the table entry's form is tested here.
                let call = self.b.create_block();
                self.gate_test(g, driver, call);
                let x = self.value_differs_dyn(t, len, ps, call);
                let hit = self.b.create_block();
                self.b.ins().brif(x, call, &[], hit, &[]);
                self.b.switch_to_block(hit);
                let w = self.b.ins().iadd_imm_s(ps, -8);
                self.gate_hit(pc, driver, t, w, 1);
                self.b.ins().jump(done, &[]);
                self.b.switch_to_block(call);
            }
            let call = self
                .b
                .ins()
                .call(self.imp.drive_src, &[self.mem, drv, lo, len, ps, nv]);
            let r = self.b.inst_results(call)[0];
            self.brif_split(r, done, make);
        } else {
            self.b.ins().jump(make, &[]);
        }
        // The waveform as the `Zero` (time 0) and the `Copy` make it.
        self.b.switch_to_block(make);
        self.clear();
        let (wa, sa) = (self.ld(addr), self.ld(src));
        let pw = self.host(wa, Some(addr), Op::C(0), Op::C(u64::from(zb)), true, out);
        self.zero_range(pw, 0, u64::from(zb));
        match self.kint(bytes).filter(|&k| k > 0 && k <= 64 && k % 8 == 0) {
            Some(k) => {
                let k = k as u64;
                let ps = self.host(sa, Some(src), Op::C(0), Op::C(k), false, out);
                let pd = self.host(wa, Some(addr), Op::C(8), Op::C(k), true, out);
                self.copy_words(pd, ps, k);
            }
            None => {
                let nv = self.ld(bytes);
                let ps = self.host(sa, Some(src), Op::C(0), Op::V(nv), false, out);
                let pd = self.host(wa, Some(addr), Op::C(8), Op::V(nv), true, out);
                self.b.ins().call(self.imp.mov, &[pd, ps, nv]);
            }
        }
        self.drive_block(pc, Ok(driver), t, wave, n, mode);
        self.b.ins().jump(done, &[]);
        self.b.switch_to_block(out);
        self.clear();
        self.leave_at(c.copy);
        self.b.switch_to_block(done);
        self.clear();
        Ok(())
    }

    /// The temporary area's length the native frame's statements trim to.
    fn nat_temp_base(&mut self) -> Value {
        match self.nat.as_ref().map(|n| n.temp_base) {
            Some(TempBase::Len(v)) => v,
            Some(TempBase::Cell(cell)) => self.b.ins().load(I64, MemFlagsData::trusted(), cell, 0),
            None => self.b.ins().load(I64, MemFlagsData::trusted(), self.mem, 0),
        }
    }

    /// Materialise a native frame at `pc` (its exit block); the builder goes on in a new block,
    /// which nothing reaches.
    fn deopt_here(&mut self, pc: u32) {
        self.leave_at(pc);
        let dead = self.b.create_block();
        self.start(dead);
    }

    /// `Inst::TempRoot`: a fat pair is recorded only when a word points into a heap
    /// (`Machine::fat_root`), checked in place; a typed temporary (native frames) and the pair
    /// that does point into a heap go to `yavs_rt_troot`, the interpreter's `TierHost::temp_root`,
    /// which says 0 where the interpreter must execute the instruction.
    fn temp_root(
        &mut self,
        prog: &Program,
        pc: u32,
        i: &Inst,
        addr: Reg,
        desc: Option<Reg>,
        ty: Option<yavs_ir::TyId>,
    ) -> Result<(), String> {
        let (slow, join) = self.slow_path(pc, i);
        match ty {
            None => {
                let rec = self.b.create_block();
                self.b.set_cold_block(rec);
                let a = self.ld(addr);
                let p = self.host(a, Some(addr), Op::C(0), Op::C(16), false, rec);
                let nf = self.gf;
                let (w0, w1) = (
                    self.b.ins().load(I64, nf, p, 0),
                    self.b.ins().load(I64, nf, p, 8),
                );
                let mut heap = None;
                for w in [w0, w1] {
                    let sp = self.b.ins().ushr_imm_s(w, 61);
                    let h = self
                        .b
                        .ins()
                        .icmp_imm_s(IntCC::Equal, sp, i64::from(space::HEAP));
                    let sh =
                        self.b
                            .ins()
                            .icmp_imm_s(IntCC::Equal, sp, i64::from(space::SHARED_HEAP));
                    let any = self.b.ins().bor(h, sh);
                    heap = Some(match heap {
                        Some(x) => self.b.ins().bor(x, any),
                        None => any,
                    });
                }
                let none = self.b.ins().bxor_imm_s(heap.expect("two words"), 1);
                self.brif_split(none, join, rec);
                self.start(rec);
                let (ty, z, n) = (self.c32(u32::MAX), self.c64(0), self.c64(0));
                let call = self
                    .b
                    .ins()
                    .call(self.imp.troot, &[self.env, self.mem, a, ty, z, n]);
                let ok = self.b.inst_results(call)[0];
                self.brif_split(ok, join, slow);
                self.start(join);
            }
            Some(t) => {
                let n = ok(yavs_ir::Ty::desc_size(&prog.types, t), "no descriptor size")?;
                let dp = match (n, desc) {
                    (0, _) => self.c64(0),
                    (_, Some(d)) => {
                        let dv = self.ld(d);
                        self.host(dv, Some(d), Op::C(0), Op::C(n), false, slow)
                    }
                    _ => return Err("recorded temporary without its descriptor".into()),
                };
                let a = self.ld(addr);
                let (tv, nv) = (self.c32(t.0), self.c64(n as i64));
                let call = self
                    .b
                    .ins()
                    .call(self.imp.troot, &[self.env, self.mem, a, tv, dp, nv]);
                let okv = self.b.inst_results(call)[0];
                self.clear();
                self.guard(okv, slow);
                self.join(join);
            }
        }
        Ok(())
    }

    /// An instruction of a native frame the interpreter executes on a frame of its own
    /// (`TierHost::native_step`, `xstep_ok`); the registers it reads go in, those it writes come
    /// back.
    fn native_step(&mut self, pc: u32, i: &Inst, f: &Func) {
        let Some(n) = &self.nat else { return };
        let (func, depth) = (n.func, n.depth);
        let temp_base = self.nat_temp_base();
        let (uses, defs) = yavs_interp::inst_regs(f, i);
        let (slow, join) = self.slow_path(pc, i);
        let slot = |b: &mut FunctionBuilder<'_>, n: usize| {
            let ss = b.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                (n.max(1) * 8) as u32,
                3,
            ));
            b.ins().stack_addr(I64, ss, 0)
        };
        let (ins, outs) = (slot(&mut self.b, uses.len()), slot(&mut self.b, defs.len()));
        // The register numbers, as `u32`s in a slot of their own.
        let (iu, od) = (
            slot(&mut self.b, uses.len().div_ceil(2)),
            slot(&mut self.b, defs.len().div_ceil(2)),
        );
        for (k, &r) in uses.iter().enumerate() {
            let v = self.ld(r);
            self.b
                .ins()
                .store(MemFlagsData::trusted(), v, ins, (k * 8) as i32);
            let idx = self.b.ins().iconst(I32, i64::from(r.0));
            self.b
                .ins()
                .store(MemFlagsData::trusted(), idx, iu, (k * 4) as i32);
        }
        for (k, &r) in defs.iter().enumerate() {
            let idx = self.b.ins().iconst(I32, i64::from(r.0));
            self.b
                .ins()
                .store(MemFlagsData::trusted(), idx, od, (k * 4) as i32);
        }
        let (fv, pv, nin, nout) = (
            self.fid(FuncId(func)),
            self.c32(pc),
            self.c32(uses.len() as u32),
            self.c32(defs.len() as u32),
        );
        let call = self.b.ins().call(
            self.imp.xstep,
            &[
                self.env, self.mem, fv, pv, depth, iu, ins, nin, od, outs, nout, temp_base,
            ],
        );
        let st = self.b.inst_results(call)[0];
        self.clear();
        let okv = self.b.ins().icmp_imm_s(IntCC::NotEqual, st, 0);
        self.guard(okv, slow);
        for (k, &r) in defs.iter().enumerate() {
            let v = self
                .b
                .ins()
                .load(I64, MemFlagsData::trusted(), outs, (k * 8) as i32);
            self.st(r, v);
        }
        // The frame's own statements must not free what a `NewFrame` made.
        if matches!(i, Inst::NewFrame { .. }) {
            let len = self.mem_ld(MEM_TEMP_LEN);
            if let Some(TempBase::Cell(cell)) = self.nat.as_ref().map(|n| n.temp_base) {
                self.b.ins().store(MemFlagsData::trusted(), len, cell, 0);
            }
        }
        // The instruction ended the process: the frame is materialised after it.
        let (out, cont) = (self.b.create_block(), self.b.create_block());
        let stop = self.b.ins().icmp_imm_s(IntCC::Equal, st, 2);
        self.b.set_cold_block(out);
        self.branch(stop, out, cont);
        self.start(out);
        self.leave_at(pc + 1);
        self.start(cont);
        self.join(join);
    }

    /// `Inst::CallNative` of a native `yavs_interp::direct_native` allows, in a frame-mode
    /// function: the argument cells go to `TierHost::native_frame` (`yavs_rt_native`), the
    /// interpreter steps the call where that does not run it.
    /// `math_real.uniform` computed in place: both seeds read and the generator's step made in
    /// integers (`yavs_interp::ieee::uniform_step`), the new seeds and the real written back. A
    /// seed out of range (the native reports it) or an address `host` does not find runs the
    /// native, which has changed nothing by then.
    fn uniform_fast(
        &mut self,
        pc: u32,
        i: &Inst,
        f: &Func,
        native: yavs_ir::NativeId,
        args: yavs_ir::Regs,
        v: [Reg; 3],
    ) -> Result<(), String> {
        let (fb, done) = (self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(fb);
        let gf = self.gf;
        let mut p = Vec::new();
        for r in v {
            let a = self.ld(r);
            p.push(self.host(a, Some(r), Op::C(0), Op::C(8), true, fb));
        }
        let s1 = self.b.ins().load(I64, gf, p[0], 0);
        let s2 = self.b.ins().load(I64, gf, p[1], 0);
        let ok1 = self
            .b
            .ins()
            .icmp_imm_s(IntCC::SignedLessThanOrEqual, s1, 2147483562);
        let ok2 = self
            .b
            .ins()
            .icmp_imm_s(IntCC::SignedLessThanOrEqual, s2, 2147483398);
        let okv = self.b.ins().band(ok1, ok2);
        self.guard(okv, fb);
        // One generator: k = s / q; t = a * (s - k * q) - k * r; t + m when negative.
        let lane = |g: &mut Self, s: Value, q: i64, a: i64, r: i64, m: i64| {
            let qv = g.c64(q);
            let k = g.b.ins().sdiv(s, qv);
            let kq = g.b.ins().imul_imm_s(k, q);
            let rem = g.b.ins().isub(s, kq);
            let ra = g.b.ins().imul_imm_s(rem, a);
            let kr = g.b.ins().imul_imm_s(k, r);
            let t = g.b.ins().isub(ra, kr);
            let neg = g.b.ins().icmp_imm_s(IntCC::SignedLessThan, t, 0);
            let wrapped = g.b.ins().iadd_imm_s(t, m);
            g.b.ins().select(neg, wrapped, t)
        };
        let t1 = lane(self, s1, 53668, 40014, 12211, 2147483563);
        let t2 = lane(self, s2, 52774, 40692, 3791, 2147483399);
        let z = self.b.ins().isub(t1, t2);
        let small = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, z, 1);
        let zw = self.b.ins().iadd_imm_s(z, 2147483562);
        let z = self.b.ins().select(small, zw, z);
        let zf = self.b.ins().fcvt_from_sint(F64, z);
        let scale = self.b.ins().f64const(4.656613e-10);
        let x = self.b.ins().fmul(zf, scale);
        let bits = self.b.ins().bitcast(I64, MemFlagsData::new(), x);
        // The native's order: the seeds, then the real.
        self.b.ins().store(gf, t1, p[0], 0);
        self.b.ins().store(gf, t2, p[1], 0);
        self.b.ins().store(gf, bits, p[2], 0);
        self.b.ins().jump(done, &[]);
        self.b.switch_to_block(fb);
        self.clear();
        self.native_direct(pc, i, f, native, args, None)?;
        self.b.ins().jump(done, &[]);
        self.start(done);
        Ok(())
    }

    fn native_direct(
        &mut self,
        pc: u32,
        i: &Inst,
        f: &Func,
        native: yavs_ir::NativeId,
        args: yavs_ir::Regs,
        dst: Option<Reg>,
    ) -> Result<(), String> {
        let rs = ok(f.regs(args), "operand list out of range")?;
        let mut cells = Vec::new();
        for &r in rs {
            cells.push(r);
            if f.reg_ty.get(r.0 as usize) == Some(&yavs_ir::RegTy::Sig) {
                cells.push(Reg(r.0 + 1));
            }
        }
        let (slow, join) = self.slow_path(pc, i);
        let slot = |b: &mut FunctionBuilder<'_>, n: usize| {
            let ss = b.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                (n.max(1) * 8) as u32,
                3,
            ));
            b.ins().stack_addr(I64, ss, 0)
        };
        let buf = slot(&mut self.b, cells.len());
        let scratch = slot(&mut self.b, 1);
        for (k, &r) in cells.iter().enumerate() {
            let v = self.ld(r);
            self.b
                .ins()
                .store(MemFlagsData::trusted(), v, buf, (k * 8) as i32);
        }
        let depth = match &self.nat {
            Some(n) => n.depth,
            None => self.c64((NATIVE_FRAME_MODE | u64::from(pc)) as i64),
        };
        let (nv, nn) = (self.c32(native.0), self.c32(cells.len() as u32));
        let call = self.b.ins().call(
            self.imp.native,
            &[self.env, self.mem, nv, buf, nn, depth, scratch],
        );
        let st = self.b.inst_results(call)[0];
        self.clear();
        let kind = self.b.ins().band_imm_s(st, 0xff);
        let mut okc = self.b.ins().icmp_imm_s(IntCC::NotEqual, kind, 0);
        if dst.is_some() {
            let has = self.b.ins().band_imm_s(st, 0x100);
            let has = self.b.ins().icmp_imm_s(IntCC::NotEqual, has, 0);
            okc = self.b.ins().band(okc, has);
        }
        self.guard(okc, slow);
        let res = dst.map(|d| {
            let v = self.b.ins().load(I64, MemFlagsData::trusted(), scratch, 0);
            self.st(d, v);
            (d, v)
        });
        // The native ended the process: a native frame is materialised after the call, a
        // frame-mode function suspends with its registers in place.
        let (out, cont) = (self.b.create_block(), self.b.create_block());
        let stop = self.b.ins().icmp_imm_s(IntCC::Equal, kind, 2);
        self.b.set_cold_block(out);
        self.branch(stop, out, cont);
        self.start(out);
        if self.nat.is_some() {
            self.leave_at(pc + 1);
        } else {
            let v = self.c32(yavs_interp::TIER_SUSPEND);
            self.leave(v);
        }
        self.start(cont);
        match res {
            Some((d, v)) if self.nat.is_none() => {
                self.cache[d.0 as usize] = Some(v);
                self.join_with(join, &[d.0]);
            }
            _ => self.join(join),
        }
        Ok(())
    }

    /// `Inst::Cat` of bytes (a string, an array of scalars) in a native frame: the pieces in a stack
    /// buffer and one call of `yavs_rt_cat`, which writes them as `Machine::cat` does or, having
    /// written nothing, sends the instruction to the slow path (a step on a frame of the host's).
    /// `false` (nothing generated) where `native::cat_inline` refuses.
    #[allow(clippy::too_many_arguments)]
    fn cat_bytes(
        &mut self,
        pc: u32,
        i: &Inst,
        f: &Func,
        dst: Reg,
        n: Reg,
        m: Reg,
        parts: &[Reg],
        scalars: u16,
        w: Width,
    ) -> bool {
        if !yavs_rt::native::cat_inline(parts.len(), w) {
            return false;
        }
        let (slow, join) = self.slow_path_x(pc, i, f);
        let ss = self.b.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            (parts.len().max(1) * 8) as u32,
            3,
        ));
        let buf = self.b.ins().stack_addr(I64, ss, 0);
        for (k, &r) in parts.iter().enumerate() {
            let v = self.ld(r);
            self.b
                .ins()
                .store(MemFlagsData::trusted(), v, buf, (k * 8) as i32);
        }
        let (d, nv, mv) = (self.ld(dst), self.ld(n), self.ld(m));
        let np = self.c32((parts.len() / 2) as u32);
        let sc = self.c32(u32::from(scalars));
        let wb = self.c32(w.bytes());
        let call = self.b.ins().call(
            self.imp.cat,
            &[self.env, self.mem, d, nv, mv, buf, np, sc, wb],
        );
        let done = self.b.inst_results(call)[0];
        let okd = self.b.ins().icmp_imm_s(IntCC::NotEqual, done, 0);
        self.guard(okd, slow);
        note_site(1);
        self.join(join);
        true
    }

    /// `Inst::Cat` of a logic array whose element size is known and whose lengths are known only at
    /// run time: the same one-block form as `cat_block` for a result of at most 64 elements, the
    /// instruction's own form otherwise. `false` (nothing generated) where the element size is not
    /// known.
    #[allow(clippy::too_many_arguments)]
    fn cat_dyn(
        &mut self,
        pc: u32,
        i: &Inst,
        f: &Func,
        dst: Reg,
        n: Reg,
        m: Reg,
        parts: &[Reg],
        scalars: u16,
        bias: u8,
    ) -> bool {
        let Some(mv) = self.kint(m).and_then(|v| u64::try_from(v).ok()) else {
            return false;
        };
        if !parts.len().is_multiple_of(2) || parts.len() > 16 || mv == 0 || mv > 64 {
            return false;
        }
        let (slow, join) = self.slow_path_x(pc, i, f);
        let nv = self.ld(n);
        let okn = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, nv, 64);
        self.guard(okn, slow);
        let total = self.b.ins().imul_imm_s(nv, mv as i64);
        let okt = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, total, 64);
        self.guard(okt, slow);
        let zero = self.c64(0);
        let ones = self.c64(-1);
        let mut words = [zero; 4];
        let mut mask = zero;
        let mut at_k = zero;
        for (j, pr) in parts.as_chunks::<2>().0.iter().enumerate() {
            let scalar = scalars >> j & 1 == 1;
            let units = if scalar {
                self.c64(1)
            } else {
                let l = self.ld(pr[1]);
                let okl = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, l, 64);
                self.guard(okl, slow);
                let u = self.b.ins().imul_imm_s(l, mv as i64);
                let oku = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, u, 64);
                self.guard(oku, slow);
                u
            };
            // The pieces fill the result from its top end.
            let end = self.b.ins().iadd(at_k, units);
            let fits = self
                .b
                .ins()
                .icmp(IntCC::UnsignedLessThanOrEqual, end, total);
            self.guard(fits, slow);
            let off0 = self.b.ins().isub(total, at_k);
            let off = self.b.ins().isub(off0, units);
            let full = self.b.ins().icmp_imm_s(IntCC::Equal, units, 64);
            let one = self.c64(1);
            let sh = self.b.ins().ishl(one, units);
            let low = self.b.ins().iadd_imm_s(sh, -1);
            let pm = self.b.ins().select(full, ones, low);
            let bits: [Value; 4] = if scalar {
                let v = self.ld(pr[0]);
                let code = self.b.ins().iadd_imm_s(v, i64::from(bias));
                // A code beyond 'U' to '-' is the interpreter's error.
                let okc = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, code, 8);
                self.guard(okc, slow);
                std::array::from_fn(|p| {
                    let b = self.b.ins().ushr_imm_s(code, p as i64);
                    self.b.ins().band_imm_s(b, 1)
                })
            } else {
                // An empty piece names no memory.
                let (load, after) = (self.b.create_block(), self.b.create_block());
                let ws: Vec<Value> = (0..4)
                    .map(|_| self.b.append_block_param(after, I64))
                    .collect();
                let nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, units, 0);
                self.b
                    .ins()
                    .brif(nz, load, &[], after, &[BlockArg::Value(zero); 4]);
                self.b.switch_to_block(load);
                let a = self.ld(pr[0]);
                let ptr = self.host(a, Some(pr[0]), Op::C(0), Op::C(32), false, slow);
                let nf = self.gf;
                let vs: Vec<BlockArg> = (0..4)
                    .map(|p| {
                        let w = self.b.ins().load(I64, nf, ptr, 8 * p);
                        BlockArg::Value(self.b.ins().band(w, pm))
                    })
                    .collect();
                self.b.ins().jump(after, &vs);
                self.b.switch_to_block(after);
                // What the load block cached does not dominate the code after it.
                self.clear();
                [ws[0], ws[1], ws[2], ws[3]]
            };
            for p in 0..4 {
                let sh = self.b.ins().ishl(bits[p], off);
                words[p] = self.b.ins().bor(words[p], sh);
            }
            let pmo = self.b.ins().ishl(pm, off);
            mask = self.b.ins().bor(mask, pmo);
            at_k = end;
        }
        // Nothing covered: no memory is touched.
        let (put, done) = (self.b.create_block(), self.b.create_block());
        self.brif_split(mask, put, done);
        self.b.switch_to_block(put);
        let d = self.ld(dst);
        let pd = self.host(d, Some(dst), Op::C(0), Op::C(32), true, slow);
        let nf = self.gf;
        let keepm = self.b.ins().bnot(mask);
        for (p, &word) in words.iter().enumerate() {
            let cur = self.b.ins().load(I64, nf, pd, 8 * p as i32);
            let keep = self.b.ins().band(cur, keepm);
            let v = self.b.ins().bor(keep, word);
            self.b.ins().store(nf, v, pd, 8 * p as i32);
        }
        self.b.ins().jump(done, &[]);
        self.b.switch_to_block(done);
        self.join(join);
        true
    }

    /// `Inst::Cat` of a logic array of at most 128 elements (two blocks) whose piece lengths are
    /// known here: the planes of all pieces are combined in registers and stored once, as
    /// `Machine::cat_block` does for one block. `false` (nothing generated) where a length is not
    /// known or does not fit that pattern; a runtime case it does not take (a code beyond 'U' to
    /// '-', memory compiled code does not reach) steps the whole instruction before any store.
    #[allow(clippy::too_many_arguments)]
    fn cat_block(
        &mut self,
        pc: u32,
        i: &Inst,
        dst: Reg,
        n: Reg,
        m: Reg,
        parts: &[Reg],
        scalars: u16,
        bias: u8,
    ) -> bool {
        let (Some(n), Some(m)) = (self.kint(n), self.kint(m)) else {
            return false;
        };
        let Some(total) = u64::try_from(n)
            .ok()
            .zip(u64::try_from(m).ok())
            .and_then(|(n, m)| n.checked_mul(m))
            .filter(|&t| t <= 128)
        else {
            return false;
        };
        // (register, units, scalar) per piece, empty ones dropped, as `cat_block` skips them.
        let mut pieces = Vec::new();
        let mut k = 0u64;
        for (j, pr) in parts.as_chunks::<2>().0.iter().enumerate() {
            if scalars >> j & 1 == 1 {
                pieces.push((pr[0], 1u64, true));
                k += 1;
            } else {
                let Some(len) = self.kint(pr[1]).and_then(|l| u64::try_from(l).ok()) else {
                    return false;
                };
                let Some(units) = len.checked_mul(m as u64).filter(|&u| u <= 128) else {
                    return false;
                };
                if units == 0 {
                    continue;
                }
                pieces.push((pr[0], units, false));
                k += units;
            }
            if k > total {
                return false;
            }
        }
        let nb = total.div_ceil(64) as usize;
        let (slow, join) = self.slow_path(pc, i);
        let zero = self.b.ins().iconst(I64, 0);
        let mut words = vec![[zero; 4]; nb];
        let mut mask = vec![0u64; nb];
        let mut at_k = 0u64;
        for &(r, units, scalar) in &pieces {
            // The piece's blocks of planes, each with its element count.
            let src: Vec<([Value; 4], u64)> = if scalar {
                let v = self.ld(r);
                let code = self.b.ins().iadd_imm_s(v, i64::from(bias));
                // A code beyond 'U' to '-' is the interpreter's error.
                let okc = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, code, 8);
                self.guard(okc, slow);
                vec![(
                    std::array::from_fn(|p| {
                        let b = self.b.ins().ushr_imm_s(code, p as i64);
                        self.b.ins().band_imm_s(b, 1)
                    }),
                    1,
                )]
            } else {
                let a = self.ld(r);
                let sb = units.div_ceil(64);
                let ptr = self.host(a, Some(r), Op::C(0), Op::C(32 * sb), false, slow);
                let nf = self.gf;
                (0..sb)
                    .map(|b| {
                        let u = (units - 64 * b).min(64);
                        let w = std::array::from_fn(|p| {
                            let w = self
                                .b
                                .ins()
                                .load(I64, nf, ptr, (32 * b + 8 * p as u64) as i32);
                            self.b.ins().band_imm_s(w, low_bits(u) as i64)
                        });
                        (w, u)
                    })
                    .collect()
            };
            // The pieces fill the result from its top end; a block of a piece may straddle two
            // of the result.
            let mut off = total - at_k - units;
            for (bits, u) in src {
                let (dw, sh) = ((off / 64) as usize, off % 64);
                for p in 0..4 {
                    let lo = self.b.ins().ishl_imm_s(bits[p], sh as i64);
                    words[dw][p] = self.b.ins().bor(words[dw][p], lo);
                    if sh + u > 64 {
                        let hi = self.b.ins().ushr_imm_s(bits[p], (64 - sh) as i64);
                        words[dw + 1][p] = self.b.ins().bor(words[dw + 1][p], hi);
                    }
                }
                mask[dw] |= low_bits(u) << sh;
                if sh + u > 64 {
                    mask[dw + 1] |= low_bits(u) >> (64 - sh);
                }
                off += u;
            }
            at_k += units;
        }
        if mask.iter().all(|&w| w == 0) {
            self.join(join);
            return true;
        }
        let d = self.ld(dst);
        let pd = self.host(d, Some(dst), Op::C(0), Op::C(32 * nb as u64), true, slow);
        let nf = self.gf;
        for (b, (ws, &mk)) in words.iter().zip(&mask).enumerate() {
            if mk == 0 {
                continue;
            }
            for (p, &word) in ws.iter().enumerate() {
                let at = (32 * b + 8 * p) as i32;
                let v = if mk == !0 {
                    word
                } else {
                    let cur = self.b.ins().load(I64, nf, pd, at);
                    let keep = self.b.ins().band_imm_s(cur, !mk as i64);
                    self.b.ins().bor(keep, word)
                };
                self.b.ins().store(nf, v, pd, at);
            }
        }
        self.join(join);
        true
    }

    /// `Inst::Deref` of an access value a `Deref` found before: its object's entry in `Mem::objs`
    /// holds the value (bits 32 and up of it are the object's index) and the address is the
    /// entry's, inline; else `yavs_rt_fast` finds the object and enters it with the value, and
    /// where that fails the interpreter executes the instruction (its error).
    fn deref(&mut self, pc: u32, i: &Inst, dst: Reg, handle: Reg, slot: Option<u64>) {
        let h = self.ld(handle);
        // A native frame's `Deref` found before whose object is still in hand (nothing since
        // could free or move it): the same handle value designates that object, a value loaded
        // from the same slot may.
        let mutant = deref_mutant();
        let held = self.nat.as_ref().and_then(|_| {
            self.derefs.iter().rev().find_map(|e| {
                let kept = matches!(self.known.get(e.dst.0 as usize),
                    Some(Some(Known::Heap(Some(k)))) if k.hi == e.obj.hi);
                let same = e.reg == Some(handle) || e.h == h;
                ((kept || mutant == Some("stale")) && (same || slot.is_some() && e.slot == slot))
                    .then_some((if same { h } else { e.h }, e.obj))
            })
        });
        let Some((h0, o)) = held else {
            return self.deref_lookup(pc, i, dst, handle, h, slot);
        };
        note_site(11);
        let off = self.c64(0);
        if h0 == h || mutant == Some("nocmp") {
            self.st(dst, o.hi);
            self.objnew = Some((dst, ObjRef { off, ..o }));
            return;
        }
        // Another value: one compare, the lookup only when it differs.
        let (reuse, other, done) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let ps = [0; 3].map(|_| self.b.append_block_param(done, I64));
        let same = self.b.ins().icmp(IntCC::Equal, h, h0);
        self.b.ins().brif(same, reuse, &[], other, &[]);
        self.b.switch_to_block(reuse);
        self.st(dst, o.hi);
        let args = [o.ptr, o.len, o.hi].map(BlockArg::Value);
        self.b.ins().jump(done, &args);
        self.b.switch_to_block(other);
        self.deref_lookup(pc, i, dst, handle, h, slot);
        let Some((_, n)) = self.objnew else {
            unreachable!("a native frame's lookup leaves its object in hand");
        };
        let args = [n.ptr, n.len, n.hi].map(BlockArg::Value);
        self.b.ins().jump(done, &args);
        self.b.switch_to_block(done);
        self.derefs.pop();
        let o = ObjRef {
            ptr: ps[0],
            len: ps[1],
            hi: ps[2],
            off,
        };
        self.note_deref(slot, handle, h, dst, o);
        self.objnew = Some((dst, o));
    }

    /// `deref` by the object table, for handle value `h`.
    fn deref_lookup(&mut self, pc: u32, i: &Inst, dst: Reg, hr: Reg, h: Value, slot: Option<u64>) {
        let (slow, join) = self.slow_path(pc, i);
        // The heap's word by the handle's tag byte (`Mem::keys`): its low half moves the scaled
        // index to the entry as `Mem::slot` does, the whole word is the entry's `tm`.
        let tb = self.b.ins().ushr_imm_s(h, 56);
        let tb = self.b.ins().ishl_imm_s(tb, 3);
        let hp = self.b.ins().iadd(self.mem, tb);
        let hk = self
            .b
            .ins()
            .load(I64, self.mf, hp, (MEM_KEYS + 8 * KEY_HANDLE as u64) as i32);
        let at = self.b.ins().ushr_imm_s(h, 32 - i64::from(OBJ_SHIFT));
        let eo = self.b.ins().bxor(at, hk);
        let eo = self.b.ins().band_imm_s(eo, (OBJS as i64 - 1) << OBJ_SHIFT);
        let ent = self.b.ins().iadd(self.mem, eo);
        // An entry with an access value is writable, and a null handle is no entry's value (its
        // word is `NO_HKEY`); the word says the entry is this machine's (another instance holds
        // the same values).
        let (fast, miss, mid) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.set_cold_block(miss);
        let eh = self
            .b
            .ins()
            .load(I64, self.mf, ent, (MEM_OBJS + OBJ_H) as i32);
        let same_h = self.b.ins().icmp(IntCC::Equal, eh, h);
        self.b.ins().brif(same_h, mid, &[], miss, &[]);
        self.b.switch_to_block(mid);
        let et = self
            .b
            .ins()
            .load(I64, self.mf, ent, (MEM_OBJS + OBJ_TM) as i32);
        let same_t = self.b.ins().icmp(IntCC::Equal, et, hk);
        self.b.ins().brif(same_t, fast, &[], miss, &[]);
        self.start(fast);
        let v = self
            .b
            .ins()
            .load(I64, self.mf, ent, (MEM_OBJS + OBJ_A) as i32);
        self.st(dst, v);
        // Frame mode: the object goes on in hand through `cont` (pointer, length, value); a way
        // that cannot vouch for the entry passes length 0, so every access takes its slow path.
        let cont = self.nat.is_none().then(|| {
            let c = self.b.create_block();
            for _ in 0..3 {
                self.b.append_block_param(c, I64);
            }
            let (ptr, len) = self.ent_obj(ent);
            let args = [ptr, len, v].map(BlockArg::Value);
            self.b.ins().jump(c, &args);
            c
        });
        if cont.is_none() {
            self.b.ins().jump(join, &[]);
        }
        self.start(miss);
        // A variant has no register array to write the address into: a cell of its own.
        let scratch = self.nat.is_some().then(|| {
            let ss = self.b.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                8,
                3,
            ));
            self.b.ins().stack_addr(I64, ss, 0)
        });
        let (regs, d) = match scratch {
            Some(sc) => (sc, self.c32(0)),
            None => (self.regs, self.c32(dst.0)),
        };
        let st = if self.nat.is_some() {
            self.b
                .ins()
                .call(self.imp.cold_deref, &[self.env, regs, self.mem, d, h]);
            self.b
                .ins()
                .load(I32, self.mf, self.mem, MEM_COLD_RET as i32)
        } else {
            let (op, z) = (self.c32(FAST_DEREF), self.c64(0));
            let c = self
                .b
                .ins()
                .call(self.imp.fast, &[self.env, regs, self.mem, op, d, h, z]);
            self.b.inst_results(c)[0]
        };
        let failed = self.b.ins().icmp_imm_s(IntCC::Equal, st, 0);
        if let Some(sc) = scratch {
            let ok = self.b.create_block();
            self.brif_split(failed, slow, ok);
            self.b.switch_to_block(ok);
            let v = self.b.ins().load(I64, MemFlagsData::trusted(), sc, 0);
            // The callback may have found the address and failed to enter the object: the entry
            // must hold what the result points into.
            let at = self.b.ins().ushr_imm_s(v, 32);
            let tk = self.heap_tag();
            let at = self.b.ins().bor(at, tk);
            let found = self.b.ins().load(I64, self.mf, ent, MEM_OBJS as i32);
            let same = self.b.ins().icmp(IntCC::Equal, found, at);
            self.guard(same, slow);
            self.st(dst, v);
            self.b.ins().jump(join, &[]);
        } else if let Some(c) = cont {
            let ok = self.b.create_block();
            self.brif_split(failed, slow, ok);
            self.start(ok);
            // As for a variant: the callback may not have entered the object.
            let v = self.ld(dst);
            let at = self.b.ins().ushr_imm_s(v, 32);
            let tk = self.heap_tag();
            let at = self.b.ins().bor(at, tk);
            let found = self.b.ins().load(I64, self.mf, ent, MEM_OBJS as i32);
            let same = self.b.ins().icmp(IntCC::Equal, found, at);
            let (ptr, len) = self.ent_obj(ent);
            let z = self.c64(0);
            let len = self.b.ins().select(same, len, z);
            let args = [ptr, len, v].map(BlockArg::Value);
            self.b.ins().jump(c, &args);
            // The interpreter's step: no entry to vouch for (a valid pointer for 0 bytes).
            self.start(join);
            let v = self.ld(dst);
            let z = self.c64(0);
            let args = [self.mem, z, v].map(BlockArg::Value);
            self.b.ins().jump(c, &args);
            self.start(c);
            let ps = self.b.block_params(c).to_vec();
            self.cache[dst.0 as usize] = Some(ps[2]);
            let off = self.c64(0);
            self.objnew = Some((
                dst,
                ObjRef {
                    ptr: ps[0],
                    len: ps[1],
                    hi: ps[2],
                    off,
                },
            ));
            return;
        } else {
            self.brif_split(failed, slow, join);
        }
        self.start(join);
        if scratch.is_some() {
            // The object stays in hand for the instructions that follow (`ObjRef`).
            let hi = self.ld(dst);
            let ptr = self
                .b
                .ins()
                .load(I64, self.mf, ent, (MEM_OBJS + OBJ_PTR) as i32);
            let len = self
                .b
                .ins()
                .load(I64, self.mf, ent, (MEM_OBJS + OBJ_LEN) as i32);
            let o = ObjRef {
                ptr,
                len,
                hi,
                off: self.c64(0),
            };
            self.note_deref(slot, hr, h, dst, o);
            self.objnew = Some((dst, o));
        }
    }

    /// Remember a `Deref` of handle value `h` from `slot` into `dst` (object `o`) for `deref`.
    fn note_deref(&mut self, slot: Option<u64>, hr: Reg, h: Value, dst: Reg, o: ObjRef<Value>) {
        if self.derefs.len() == 16 {
            self.derefs.remove(0);
        }
        self.derefs.push(Found {
            slot,
            reg: Some(hr),
            h,
            dst,
            obj: o,
        });
    }

    /// A `WaitOn` and the `Suspend` after it through `yavs_rt_wait` (`TierHost::wait_suspend`).
    fn wait_suspend(&mut self, pc: u32, sig: Reg) {
        if self.no_native() {
            return;
        }
        let (pcv, lo, len) = (self.c32(pc), self.ld(sig), self.ld(Reg(sig.0 + 1)));
        self.call_go(self.imp.wait, &[pcv, lo, len], false);
    }

    /// A `WaitOn` that is not the last of its wait: the kernel's registration of the waiter it
    /// had at the last wait, else the instruction (`yavs_rt_wait_on`).
    fn wait_on(&mut self, pc: u32, sig: Reg) {
        if self.no_native() {
            return;
        }
        let (pcv, lo, len) = (self.c32(pc), self.ld(sig), self.ld(Reg(sig.0 + 1)));
        self.call_go(self.imp.wait_on, &[pcv, lo, len], true);
    }

    /// A `WaitAt` (a `WaitFor` with `rel`) and the `Suspend` after it through `yavs_rt_wait_at`:
    /// the kernel takes the timeout and the process suspends, else the instruction runs as before
    /// (a step, a signal callback) and the `Suspend` follows.
    fn wait_at(&mut self, pc: u32, t: Reg, rel: bool) {
        let (pcv, tv, r) = (self.c32(pc), self.ld(t), self.c64(i64::from(rel)));
        self.call_go(self.imp.wait_at, &[pcv, tv, r], true);
    }

    /// `TimedOut` from the kernel context (`yavs_rt_timed_out`), else stepped.
    fn timed_out(&mut self, pc: u32, inst: &Inst, dst: Reg) {
        let (slow, join) = self.slow_path(pc, inst);
        let call = self.b.ins().call(self.imp.timed_out, &[self.mem]);
        let r = self.b.inst_results(call)[0];
        let ok = self.b.ins().icmp_imm_s(IntCC::NotEqual, r, 2);
        self.guard(ok, slow);
        let v = self.b.ins().uextend(I64, r);
        self.st(dst, v);
        self.join(join);
    }

    /// The wait that names the same signals every time, at its first statement: the process
    /// suspends at the `Suspend` at `at` when the kernel still holds the last wait
    /// (`yavs_rt_wait_same`).
    fn wait_same(&mut self, at: u32, edge: bool) {
        if self.no_native() {
            return;
        }
        let (pcv, z) = (self.c32(at), self.c64(0));
        let lo = self.c64(if edge { WAIT_SAME_EDGE as i64 } else { 0 });
        self.call_go(self.imp.wait_same, &[pcv, lo, z], true);
    }

    /// `WaitEdge` on the kernel itself (no register read, `yavs_rt_wait_edge`); else the
    /// instruction through `yavs_rt_signal`.
    fn wait_edge(&mut self, pc: u32, sig: Reg, kind: u8) {
        let (slow, join) = self.slow_signal(pc, 0);
        let (lo, len, k) = (
            self.ld(sig),
            self.ld(Reg(sig.0 + 1)),
            self.c32(u32::from(kind)),
        );
        let call = self
            .b
            .ins()
            .call(self.imp.wait_edge, &[self.env, self.mem, lo, len, k]);
        let r = self.b.inst_results(call)[0];
        let done = self.b.ins().icmp_imm_s(IntCC::NotEqual, r, 0);
        self.guard(done, slow);
        self.join(join);
    }
}

/// Compile every function of `prog` the tier can take; the others stay interpreted and are
/// listed in [`ClifTier::notes`].
pub fn compile(prog: &Program, max_size: usize) -> Result<crate::ClifTier, Error> {
    let mut jit = Jit::new()?;
    let mut notes = Vec::new();
    let mut ids = Vec::new();
    let mut kinds = HashMap::new();
    let mut inline = 0;
    let mut instrs = 0;
    let mut times = Vec::new();
    let t0 = std::time::Instant::now();
    for (id, _) in prog.funcs.iter() {
        let Some(f) = prog.func(id) else { continue };
        if f.kind == FuncKind::Elab {
            continue;
        }
        if f.code.len() > max_size {
            notes.push((
                id,
                format!(
                    "{} IR instructions, over the size cap of {max_size} (--tier-max-size)",
                    f.code.len()
                ),
            ));
            continue;
        }
        let t = std::time::Instant::now();
        let r = jit.define(prog, id, f);
        times.push((f.code.len(), t.elapsed()));
        match r {
            Ok((cid, stepped)) => {
                instrs += f.code.len();
                inline += f.code.len().saturating_sub(stepped.len());
                for k in stepped {
                    *kinds.entry(k).or_insert(0) += 1;
                }
                ids.push((id, cid, f.reg_ty.len()))
            }
            Err(why) => notes.push((id, why)),
        }
    }
    // Every function that runs on native frames has its variant, for the interpreter's calls and
    // for callers in other modules.
    for (id, f) in prog
        .funcs
        .iter()
        .filter_map(|(id, _)| prog.func(id).map(|f| (id, f)))
    {
        if f.kind != FuncKind::Elab && f.code.len() <= max_size {
            jit.make_native(prog, id);
        }
    }
    jit.finalize()?;
    let compile_time = t0.elapsed();
    let mut natives = vec![0usize; prog.funcs.len()];
    let mut calls = vec![0usize; prog.funcs.len()];
    for (id, n, c) in jit.variants() {
        natives[id.0 as usize] = n;
        calls[id.0 as usize] = c;
    }
    let mut funcs = vec![None; prog.funcs.len()];
    for (id, cid, nregs) in ids {
        let lean = prog.func(id).is_some_and(yavs_rt::regs::no_table);
        funcs[id.0 as usize] = Some((jit.entry(cid), nregs, lean));
    }
    let mut interpreted: Vec<(String, usize)> = kinds.into_iter().collect();
    interpreted.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    Ok(crate::ClifTier {
        _jit: std::sync::Mutex::new(jit),
        funcs,
        natives,
        calls,
        notes,
        compile_time,
        interpreted,
        inline,
        instrs,
        times,
    })
}

/// The condition of a `numeric_std` or Synopsys relational operator on integers.
fn int_cc(k: yavs_ir::ieee::Cmp, signed: bool) -> IntCC {
    use yavs_ir::ieee::Cmp;
    match (k, signed) {
        (Cmp::Gt, false) => IntCC::UnsignedGreaterThan,
        (Cmp::Lt, false) => IntCC::UnsignedLessThan,
        (Cmp::Le, false) => IntCC::UnsignedLessThanOrEqual,
        (Cmp::Ge, false) => IntCC::UnsignedGreaterThanOrEqual,
        (Cmp::Gt, true) => IntCC::SignedGreaterThan,
        (Cmp::Lt, true) => IntCC::SignedLessThan,
        (Cmp::Le, true) => IntCC::SignedLessThanOrEqual,
        (Cmp::Ge, true) => IntCC::SignedGreaterThanOrEqual,
        (Cmp::Eq, _) => IntCC::Equal,
        (Cmp::Ne, _) => IntCC::NotEqual,
    }
}
