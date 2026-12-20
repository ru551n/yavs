//! The process interface the interpreter and the LLVM tier implement.

use crate::error::{ErrorKind, SimError};
use crate::signal::{
    BQuick, DelayMode, DriverId, ForceMode, Quick, Range, SigRef, Signal, SignalId, Txn, TxnList,
    VQuick, Waveform,
};
use crate::time::{Time, Unit};
use crate::value::{Buf, LogicVec, Value, ValueRef};
use smallvec::SmallVec;
use std::sync::atomic::AtomicU64;
use yavs_logic::StdULogic;

/// Stable id of a process: its index in elaboration order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProcId(pub u32);

/// `severity_level`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Note,
    Warning,
    Error,
    Failure,
}

/// A VHDL process.
///
/// `run` executes from the point of the last suspension until the next `wait` statement,
/// then returns. Before returning it states what it waits for with [`Ctx::wait_on`] and
/// [`Ctx::wait_for`]/[`Ctx::wait_at`]; returning with neither waits forever (a terminated
/// process or a bare `wait;`).
///
/// A `wait until` condition belongs to the process: on resumption it evaluates the condition
/// and, when false and not [`Ctx::timed_out`], suspends again with the same sensitivity and
/// the same absolute deadline.
///
/// `run` may execute on any worker thread. It must only read signals through `ctx` and touch
/// no state shared with other processes, unless the process was built as `serial` (shared
/// variables and, through M3, every caller of a protected type).
pub trait Process: Send {
    fn run(&mut self, ctx: &mut Ctx<'_>) -> Result<(), SimError>;

    /// The process touches state shared with other processes (shared variables, protected
    /// objects, disk files): the kernel runs it as if built with `ProcFlags::serial`.
    fn serial(&self) -> bool {
        false
    }

    /// The process suspends at more than one point: the kernel orders it as if built with
    /// `ProcFlags::several_waits`.
    fn several_waits(&self) -> bool {
        false
    }

    fn concurrent_call(&self) -> bool {
        false
    }

    /// The function an interpreted process starts in (an IR `FuncId`), for the profiler's
    /// source lines.
    /// The statement (an IR `StmtId`) a suspended interpreted process stands at, for a hang
    /// report; `None` where it is not known (compiled code, no code).
    fn wait_stmt(&self) -> Option<u32> {
        None
    }

    fn entry_func(&self) -> Option<u32> {
        None
    }

    /// The process is a clock generator (`ToggleProcess`): its driver and the delay it assigns
    /// the complement after. The kernel then re-arms the transaction itself when it matures
    /// (`SimControl::rearm`) and leaves the process suspended.
    fn generator(&self) -> Option<(DriverId, Time)> {
        None
    }

    /// The process as `Any`, so an observer that knows its implementation can reach its
    /// state while it is suspended (`Hook::with_process`: VHPI reads and writes variables).
    /// For the work counters: the whole gathers compiled code copied from a record image and the
    /// leaves of whole scatters it spared, that the kernel has not heard of yet.
    fn images_tail(&self) -> (u64, u64) {
        (0, 0)
    }

    fn as_any(&mut self) -> Option<&mut dyn std::any::Any> {
        None
    }

    /// A [`CopyProcess`]: its parts, so the kernel can make a run of it itself
    /// (`SimControl::forward_copies`).
    fn copy_parts(&self) -> Option<&[(SigRef, DriverId, Range)]> {
        None
    }
}

impl<F: FnMut(&mut Ctx<'_>) -> Result<(), SimError> + Send> Process for F {
    fn run(&mut self, ctx: &mut Ctx<'_>) -> Result<(), SimError> {
        self(ctx)
    }
}

/// A process whose whole body is `target <= source;` (zero delay) of signals of the same
/// structure: the kernel copies each source part to its driver and waits for the sources, with
/// no process code (the elaborator recognises the shape, #529). Parts are in element order.
pub struct CopyProcess {
    /// Source part, the driver of the matching target part, that target part.
    parts: Vec<(SigRef, DriverId, Range)>,
    buf: Vec<u8>,
}

impl CopyProcess {
    pub fn new(parts: Vec<(SigRef, DriverId, Range)>) -> CopyProcess {
        CopyProcess {
            parts,
            buf: Vec::new(),
        }
    }
}

impl Process for CopyProcess {
    fn run(&mut self, ctx: &mut Ctx<'_>) -> Result<(), SimError> {
        let ty = |ctx: &Ctx<'_>, r: SigRef| {
            ctx.sh
                .signals
                .get(r.signal.0 as usize)
                .map(|s| s.ty.elem)
                .ok_or_else(|| ctx.error(ErrorKind::BadRef(format!("signal {}", r.signal.0))))
        };
        for &(src, d, dst) in &self.parts {
            let n = src.range.map_or(0, |r| r.len) as usize;
            match ty(ctx, src)? {
                crate::value::Elem::Logic => {
                    self.buf.resize(n.div_ceil(64) * 32, 0);
                    ctx.read_into(src, &mut self.buf)?;
                    ctx.assign_blocks(d, Some(dst), Time::ZERO, &self.buf, DelayMode::INERTIAL)?;
                }
                crate::value::Elem::Bytes(es) => {
                    self.buf.resize(n * es as usize, 0);
                    ctx.read_into(src, &mut self.buf)?;
                    ctx.assign_bytes(d, Some(dst), Time::ZERO, &self.buf, DelayMode::INERTIAL)?;
                }
            }
        }
        if !ctx.wait_same() {
            for &(src, _, _) in &self.parts {
                ctx.wait_on(src)?;
            }
        }
        Ok(())
    }

    fn copy_parts(&self) -> Option<&[(SigRef, DriverId, Range)]> {
        Some(&self.parts)
    }
}

/// The operator of a [`GateProcess`]: the IEEE 1164 logical operators (BIT and BOOLEAN use the
/// codes of '0' and '1', so the same tables hold for them) and the predefined `=` and `/=`
/// (a BOOLEAN result; equal codes are equal values).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    Not,
    And,
    Or,
    Xor,
    Nand,
    Nor,
    Xnor,
    Eq,
    Ne,
}

impl Gate {
    /// The binary operator and whether the result is negated; `None` for `not`.
    fn parts(self) -> (Option<yavs_logic::BinOp>, bool) {
        use yavs_logic::BinOp::*;
        match self {
            Gate::Not | Gate::Eq | Gate::Ne => (None, true),
            Gate::And => (Some(And), false),
            Gate::Or => (Some(Or), false),
            Gate::Xor => (Some(Xor), false),
            Gate::Nand => (Some(And), true),
            Gate::Nor => (Some(Or), true),
            Gate::Xnor => (Some(Xor), true),
        }
    }

    /// A relational operator (one BOOLEAN result for operands of any length).
    fn rel(self) -> bool {
        matches!(self, Gate::Eq | Gate::Ne)
    }

    /// The BOOLEAN code of the relation for operands that are `equal`.
    #[inline]
    fn rel_code(self, equal: bool) -> u8 {
        2 + (equal == (self == Gate::Eq)) as u8
    }

    #[inline]
    fn code(self, a: u8, b: u8) -> u8 {
        use yavs_logic::tables::{AND, NOT, OR, XOR};
        if self.rel() {
            return self.rel_code(a == b);
        }
        let (a, b) = (a as usize & 15, b as usize & 15);
        let v = match self.parts().0 {
            None => a as u8,
            Some(yavs_logic::BinOp::And) => AND[a][b],
            Some(yavs_logic::BinOp::Or) => OR[a][b],
            Some(_) => XOR[a][b],
        };
        if self.parts().1 { NOT[v as usize] } else { v }
    }

    #[inline]
    fn block(self, a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
        use yavs_logic::Planes;
        let (op, neg) = self.parts();
        let v = op.map_or(a, |op| Planes::bin_block(op, a, b));
        if neg { Planes::not_block(v) } else { v }
    }
}

/// A logic value known at elaboration (a literal, a constant): the code of its first element
/// and its plane blocks as `Ctx::read_into` gives them.
pub struct Lit {
    code: u8,
    blocks: Vec<u8>,
}

impl Lit {
    pub fn new(v: &LogicVec) -> Lit {
        let blocks = v.repr().blocks();
        Lit {
            code: v.get(0) as u8,
            blocks: blocks
                .iter()
                .flat_map(|b| b.iter().flat_map(|w| w.to_le_bytes()))
                .collect(),
        }
    }
}

/// What a [`GateProcess`] or [`MuxProcess`] reads: a signal part (the process waits for it) or
/// a value known at elaboration.
pub enum Src {
    Sig(SigRef),
    Lit(Lit),
}

impl Src {
    /// The code of the one element.
    #[inline(always)]
    fn code(&self, ctx: &Ctx<'_>) -> Result<u8, SimError> {
        match self {
            Src::Sig(r) => ctx.elem_code(r.signal, r.range.map_or(0, |r| r.offset)),
            Src::Lit(l) => Ok(l.code),
        }
    }

    /// The plane blocks: `buf` when a signal is read, else the value's own.
    #[inline(always)]
    fn blocks<'a>(&'a self, ctx: &Ctx<'_>, buf: &'a mut [u8]) -> Result<&'a [u8], SimError> {
        match self {
            Src::Sig(r) => ctx.read_into(*r, buf).map(|()| &*buf),
            Src::Lit(l) => Ok(&l.blocks),
        }
    }

    fn wait(&self, ctx: &mut Ctx<'_>) -> Result<(), SimError> {
        match self {
            Src::Sig(r) => ctx.wait_on(*r),
            Src::Lit(_) => Ok(()),
        }
    }
}

/// Plane blocks are equal; one block (up to 64 elements) is compared as a fixed size, with no
/// call.
#[inline(always)]
fn blocks_eq(x: &[u8], y: &[u8]) -> bool {
    match (<&[u8; 32]>::try_from(x), <&[u8; 32]>::try_from(y)) {
        (Ok(x), Ok(y)) => x == y,
        _ => x == y,
    }
}

/// `assign` of a logic value given as plane blocks: the zero-delay case of up to 64 elements
/// takes the planes fast path, anything else builds a value. Not `assign_blocks`: a third
/// caller in this crate stops its inlining into `CopyProcess::run` (+1% instructions on a CPU
/// design).
#[inline]
fn assign_logic(
    ctx: &mut Ctx<'_>,
    d: DriverId,
    dst: Range,
    delay: Time,
    blocks: &[u8],
    mode: DelayMode,
) -> Result<(), SimError> {
    let chunks = blocks.as_chunks::<32>().0;
    if dst.len <= 64
        && delay == Time::ZERO
        && let Some(b) = chunks.first()
        && ctx.assign_planes_now(d, Some(dst), words(b))
    {
        return Ok(());
    }
    let v = LogicVec::from_repr(yavs_logic::Planes::from_blocks(
        dst.len as usize,
        chunks.iter().map(words).collect(),
    ));
    ctx.assign(d, Some(dst), &[(delay, &v)], mode)
}

/// A process whose whole body is `target <= a op b;` (or `not a`) on logic signal parts or
/// values known at elaboration, of one length (`std_ulogic`, BIT, BOOLEAN and vectors of them):
/// the kernel reads the operands, applies the table and assigns, with no process code (the
/// elaborator recognises the shape, #779). The operands are read whole, so a part of one
/// element is a scalar gate. `=` and `/=` give one BOOLEAN element for operands of any length
/// (#786).
pub struct GateProcess {
    gate: Gate,
    a: Src,
    /// The second operand; `a` again for `not`.
    b: Src,
    /// The length of the operands.
    len: u32,
    driver: DriverId,
    dst: Range,
    delay: Time,
    mode: DelayMode,
    buf: Vec<u8>,
    buf2: Vec<u8>,
    out: Vec<u8>,
}

impl GateProcess {
    /// `a` and `b` have `len` elements (`b` is `a` for `not`), `dst` as many (one for `=`).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        gate: Gate,
        a: Src,
        b: Src,
        len: u32,
        driver: DriverId,
        dst: Range,
        delay: Time,
        mode: DelayMode,
    ) -> GateProcess {
        let n = if len > 1 {
            (len as usize).div_ceil(64) * 32
        } else {
            0
        };
        GateProcess {
            gate,
            a,
            b,
            len,
            driver,
            dst,
            delay,
            mode,
            buf: vec![0; n],
            buf2: vec![0; n],
            out: vec![0; if gate.rel() { 0 } else { n }],
        }
    }
}

impl Process for GateProcess {
    fn run(&mut self, ctx: &mut Ctx<'_>) -> Result<(), SimError> {
        if self.len == 1 {
            let c = self.gate.code(self.a.code(ctx)?, self.b.code(ctx)?);
            ctx.assign_code(self.driver, Some(self.dst), self.delay, c, self.mode)?;
        } else {
            let x = self.a.blocks(ctx, &mut self.buf)?;
            let y = self.b.blocks(ctx, &mut self.buf2)?;
            if self.gate.rel() {
                let c = self.gate.rel_code(blocks_eq(x, y));
                ctx.assign_code(self.driver, Some(self.dst), self.delay, c, self.mode)?;
            } else {
                let (x, y) = (x.as_chunks::<32>().0, y.as_chunks::<32>().0);
                for ((o, x), y) in self.out.as_chunks_mut::<32>().0.iter_mut().zip(x).zip(y) {
                    let v = self.gate.block(words(x), words(y));
                    for (d, w) in o.as_chunks_mut::<8>().0.iter_mut().zip(v) {
                        *d = w.to_le_bytes();
                    }
                }
                assign_logic(ctx, self.driver, self.dst, self.delay, &self.out, self.mode)?;
            }
        }
        if !ctx.wait_same() {
            self.a.wait(ctx)?;
            if self.b_is_other() {
                self.b.wait(ctx)?;
            }
        }
        Ok(())
    }
}

impl GateProcess {
    /// `b` is a second operand (not the `a` that `not` repeats).
    fn b_is_other(&self) -> bool {
        match (&self.a, &self.b) {
            (Src::Sig(a), Src::Sig(b)) => a != b,
            _ => true,
        }
    }
}

/// One target part of a [`MuxProcess`]: what its two arms read and the driver and range it
/// assigns.
pub struct MuxPart {
    pub elem: crate::value::Elem,
    /// The arms: `[else, then]`.
    pub arms: [Src; 2],
    pub driver: DriverId,
    pub dst: Range,
}

/// The condition of a [`MuxProcess`].
pub enum Cond {
    /// One logic element is one of a set of codes: bit `c` of `mask` is set when code `c` makes
    /// the condition true (`x = '1'`, `x /= '0'`, `?? x`, a BOOLEAN name).
    Mask { sig: SigRef, mask: u16 },
    /// The predefined `a = b` (`/=` when `ne`) of two logic operands of `len` elements.
    Eq { a: Src, b: Src, len: u32, ne: bool },
}

/// A process whose whole body is `target <= a when c else b;` with a [`Cond`]: the kernel
/// evaluates it, copies the selected arm (signal parts of the structure of the target, or a
/// logic value known at elaboration) to the drivers and waits for the condition and both arms,
/// with no process code (#786). The copy is that of [`CopyProcess`].
pub struct MuxProcess {
    cond: Cond,
    parts: Vec<MuxPart>,
    /// The `after` delay of each arm: `[else, then]`.
    delay: [Time; 2],
    mode: DelayMode,
    buf: Vec<u8>,
    /// What `Cond::Eq` reads, when it has more than one element.
    cbuf: [Vec<u8>; 2],
}

impl MuxProcess {
    pub fn new(cond: Cond, parts: Vec<MuxPart>, delay: [Time; 2], mode: DelayMode) -> MuxProcess {
        let n = (parts.iter())
            .map(|p| match p.elem {
                crate::value::Elem::Logic => (p.dst.len as usize).div_ceil(64) * 32,
                crate::value::Elem::Bytes(w) => p.dst.len as usize * w as usize,
            })
            .max()
            .unwrap_or(0);
        let cn = match &cond {
            Cond::Eq { len, .. } if *len > 1 => (*len as usize).div_ceil(64) * 32,
            _ => 0,
        };
        MuxProcess {
            cond,
            parts,
            delay,
            mode,
            buf: vec![0; n],
            cbuf: [vec![0; cn], vec![0; cn]],
        }
    }
}

impl Process for MuxProcess {
    fn run(&mut self, ctx: &mut Ctx<'_>) -> Result<(), SimError> {
        let sel = match &self.cond {
            Cond::Mask { sig, mask } => {
                let c = ctx.elem_code(sig.signal, sig.range.map_or(0, |r| r.offset))?;
                (*mask >> (c & 15)) as usize & 1
            }
            Cond::Eq { a, b, len, ne } => {
                let equal = if *len == 1 {
                    a.code(ctx)? == b.code(ctx)?
                } else {
                    let [x, y] = &mut self.cbuf;
                    blocks_eq(a.blocks(ctx, x)?, b.blocks(ctx, y)?)
                };
                (equal != *ne) as usize
            }
        };
        let delay = self.delay[sel];
        for p in &self.parts {
            let src = &p.arms[sel];
            match p.elem {
                crate::value::Elem::Logic if p.dst.len == 1 => {
                    let c = src.code(ctx)?;
                    ctx.assign_code(p.driver, Some(p.dst), delay, c, self.mode)?;
                }
                crate::value::Elem::Logic => {
                    let n = (p.dst.len as usize).div_ceil(64) * 32;
                    let b = src.blocks(ctx, &mut self.buf[..n])?;
                    assign_logic(ctx, p.driver, p.dst, delay, b, self.mode)?;
                }
                crate::value::Elem::Bytes(w) => {
                    let Src::Sig(r) = src else {
                        return Err(ctx.error(ErrorKind::BadRef(
                            "a literal arm for a byte signal (this is a bug in yavs: the \
                             elaborator builds literal arms of logic signals only)"
                                .into(),
                        )));
                    };
                    let b = &mut self.buf[..p.dst.len as usize * w as usize];
                    ctx.read_into(*r, b)?;
                    ctx.assign_bytes(p.driver, Some(p.dst), delay, b, self.mode)?;
                }
            }
        }
        if !ctx.wait_same() {
            match &self.cond {
                Cond::Mask { sig, .. } => ctx.wait_on(*sig)?,
                Cond::Eq { a, b, .. } => {
                    a.wait(ctx)?;
                    b.wait(ctx)?;
                }
            }
            for p in &self.parts {
                for a in &p.arms {
                    a.wait(ctx)?;
                }
            }
        }
        Ok(())
    }
}

/// An operand of a [`ProgNode`]: a signal part or a value, or the result of an earlier node.
pub enum Opnd {
    Src(Src),
    Node(u32),
}

/// One operation of a [`ProgProcess`], over operands of `len` elements: a logical operator
/// (`b` is `a` again for `not`) or `=`/`/=`, or a test of one logic element against a set of
/// codes (bit `c` of the mask set when code `c` passes). Results of one element
/// (`len` 1, relations, tests) are BOOLEAN or logic codes; longer ones plane blocks.
pub enum ProgOp {
    Gate(Gate, Opnd, Opnd),
    Mask(SigRef, u16),
    /// One element of a byte signal holds these bytes (`/=` when the flag is set).
    Bytes(SigRef, Vec<u8>, bool),
}

pub struct ProgNode {
    pub op: ProgOp,
    pub len: u32,
}

/// One arm of a [`ProgProcess`]: when its condition (a BOOLEAN; the last arm has none) holds,
/// the target parts take `vals`. The nodes of the condition and of the values are run only when
/// the arm is reached.
pub struct ProgArm {
    pub cond: Option<Opnd>,
    pub cond_nodes: std::ops::Range<u32>,
    pub vals: Vec<Opnd>,
    pub val_nodes: std::ops::Range<u32>,
    pub delay: Time,
}

/// One target part of a [`ProgProcess`].
pub struct ProgPart {
    pub elem: crate::value::Elem,
    pub driver: DriverId,
    pub dst: Range,
}

/// A process whose whole body is `target <= v1 when c1 else v2 when c2 else ... else vn;` (or
/// a plain `target <= v;`) over trees of logical operators, relations and element tests on
/// signal parts and values known at elaboration: the kernel evaluates the first arm whose
/// condition holds and assigns its values, with no process code (#788). Operands are of one
/// type and length by construction, so nothing can fail; the assignment, and the wait for every
/// signal the statement reads, are those of [`GateProcess`] and [`MuxProcess`].
pub struct ProgProcess {
    nodes: Vec<ProgNode>,
    arms: Vec<ProgArm>,
    parts: Vec<ProgPart>,
    mode: DelayMode,
    /// Every signal part the statement reads, once.
    waits: Vec<SigRef>,
    /// The result of each node of one element.
    codes: Vec<u8>,
    /// The result of each node of more than one element (plane blocks).
    bufs: Vec<Vec<u8>>,
    /// Where a signal operand is read.
    scratch: [Vec<u8>; 2],
    /// The program folded into one table, where it can be (`Table::of`).
    table: Option<Table>,
    /// `checked`.
    check: bool,
}

/// The most entries a [`Table`] has.
const TABLE_MAX: usize = 4096;

/// The entry of a [`Table`] where no arm is taken.
const NO_ARM: u8 = 0xff;

/// A program of [`ProgProcess`] with one logic element as target, folded into a table at
/// build: the entry at the index made of its inputs' codes is the code assigned and the arm
/// that assigns it (`code | arm << 4`, `NO_ARM`). An input is an element of a signal, or a
/// node of more than one element, or a `Bytes` test, run first (`pre`); each input's codes go
/// to the classes its uses tell apart (`TableIn::map`, weighted).
struct Table {
    pre: Vec<u32>,
    ins: Vec<TableIn>,
    t: Vec<u8>,
}

struct TableIn {
    src: TableSrc,
    /// Per code, its class times the input's weight; `t.len()` for a code that cannot occur.
    map: [u32; 16],
}

#[derive(Clone, Copy, PartialEq)]
enum TableSrc {
    /// An element of a logic signal.
    Elem(SignalId, u32),
    /// The code of a node of `pre`.
    Node(u32),
    /// The code of a `Bytes` node, tested here.
    Bytes(u32),
}

impl Table {
    /// The table of a program, or `None` where it is not one logic element of scalar nodes or
    /// would be larger than `TABLE_MAX`.
    fn of(nodes: &[ProgNode], arms: &[ProgArm], parts: &[ProgPart]) -> Option<Table> {
        let [p] = parts else { return None };
        if !matches!(p.elem, crate::value::Elem::Logic) || p.dst.len != 1 || arms.len() > 15 {
            return None;
        }
        // A node is scalar (a code that its users read) or run before (`pre`).
        let scalar = |n: &ProgNode| match n.op {
            ProgOp::Gate(g, ..) => n.len == 1 || g.rel(),
            ProgOp::Mask(..) | ProgOp::Bytes(..) => true,
        };
        let pre: Vec<u32> = (0..nodes.len() as u32)
            .filter(|&i| nodes[i as usize].len != 1)
            .collect();
        // The input a node of a scalar result is, when it is one.
        let node_in = |j: u32| match nodes[j as usize].op {
            ProgOp::Bytes(..) => Some(TableSrc::Bytes(j)),
            _ if pre.contains(&j) => Some(TableSrc::Node(j)),
            _ => None,
        };
        let mut ins: Vec<(TableSrc, Vec<Vec<u8>>)> = Vec::new();
        // Note a use of input `src`: `key(c)` is what the use makes of code `c`.
        let mut use_ = |src: TableSrc, key: &dyn Fn(u8) -> Vec<u8>| {
            let k = match ins.iter().position(|(s, _)| *s == src) {
                Some(k) => k,
                None => {
                    ins.push((src, vec![Vec::new(); 9]));
                    ins.len() - 1
                }
            };
            for c in 0..9u8 {
                ins[k].1[c as usize].extend(key(c));
            }
        };
        let elem = |r: &SigRef| TableSrc::Elem(r.signal, r.range.map_or(0, |r| r.offset));
        // A scalar operand: an input or a node of the program (scalar, earlier), or a value.
        let ok = |o: &Opnd, i: usize| match o {
            Opnd::Node(j) => (*j as usize) < i && scalar(&nodes[*j as usize]),
            Opnd::Src(_) => true,
        };
        for (i, n) in nodes.iter().enumerate() {
            match &n.op {
                ProgOp::Mask(r, mask) => {
                    let m = *mask;
                    use_(elem(r), &|c| vec![(m >> (c & 15)) as u8 & 1]);
                }
                ProgOp::Bytes(..) => use_(TableSrc::Bytes(i as u32), &|c| vec![c]),
                ProgOp::Gate(g, a, b) if n.len == 1 => {
                    let g = *g;
                    if !ok(a, i) || !ok(b, i) {
                        return None;
                    }
                    // Both operands: the row and the column of the code in the gate's table.
                    let key = |c: u8| {
                        (0..16u8)
                            .flat_map(|x| [g.code(c, x), g.code(x, c)])
                            .collect()
                    };
                    for o in [a, b] {
                        match o {
                            Opnd::Src(Src::Sig(r)) => use_(elem(r), &key),
                            Opnd::Node(j) => {
                                if let Some(x) = node_in(*j) {
                                    use_(x, &key);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                ProgOp::Gate(g, ..) if g.rel() => use_(TableSrc::Node(i as u32), &|c| vec![c]),
                ProgOp::Gate(..) => {}
            }
        }
        for a in arms {
            let [v] = &a.vals[..] else { return None };
            for o in a.cond.iter().chain([v]) {
                if !ok(o, nodes.len()) {
                    return None;
                }
                match o {
                    Opnd::Src(Src::Sig(r)) => use_(elem(r), &|c| vec![c]),
                    Opnd::Node(j) => {
                        if let Some(x) = node_in(*j) {
                            use_(x, &|c| vec![c]);
                        }
                    }
                    _ => {}
                }
            }
        }
        // Classes per input (the codes a node of `pre` can have: 2 and 3), the representative
        // code of each, and the weights.
        let mut size = 1usize;
        let mut reps: Vec<Vec<u8>> = Vec::new();
        let mut tins = Vec::new();
        for (src, keys) in &ins {
            let codes: &[u8] = match src {
                TableSrc::Elem(..) => &[0, 1, 2, 3, 4, 5, 6, 7, 8],
                TableSrc::Node(_) | TableSrc::Bytes(_) => &[2, 3],
            };
            let mut rep: Vec<u8> = Vec::new();
            let mut map = [u32::MAX; 16];
            for &c in codes {
                let k = match rep
                    .iter()
                    .position(|&r| keys[r as usize] == keys[c as usize])
                {
                    Some(k) => k,
                    None => {
                        rep.push(c);
                        rep.len() - 1
                    }
                };
                map[c as usize] = (k * size) as u32;
            }
            size = size.checked_mul(rep.len()).filter(|&n| n <= TABLE_MAX)?;
            reps.push(rep);
            tins.push(TableIn { src: *src, map });
        }
        for t in &mut tins {
            for m in &mut t.map {
                if *m == u32::MAX {
                    *m = size as u32;
                }
            }
        }
        // Every entry: the program run on the representative codes, as `ProgProcess::run` would.
        let mut t = Vec::with_capacity(size);
        let mut env = vec![0u8; ins.len()];
        let mut vals = vec![0u8; nodes.len()];
        for x in 0..size {
            let mut rest = x;
            for (k, rep) in reps.iter().enumerate() {
                env[k] = rep[rest % rep.len()];
                rest /= rep.len();
            }
            let input = |src: TableSrc| env[tins.iter().position(|t| t.src == src).unwrap()];
            let val = |o: &Opnd, vals: &[u8]| match o {
                Opnd::Src(Src::Sig(r)) => input(elem(r)),
                Opnd::Src(Src::Lit(l)) => l.code,
                Opnd::Node(j) => node_in(*j).map_or(vals[*j as usize], input),
            };
            for (i, n) in nodes.iter().enumerate() {
                vals[i] = match &n.op {
                    ProgOp::Mask(r, mask) => 2 + ((*mask >> (input(elem(r)) & 15)) & 1) as u8,
                    ProgOp::Gate(g, a, b) if n.len == 1 => g.code(val(a, &vals), val(b, &vals)),
                    _ => 0,
                };
            }
            let e = (arms.iter().enumerate())
                .find(|(_, a)| a.cond.as_ref().is_none_or(|c| val(c, &vals) == 3))
                .map_or(NO_ARM, |(ai, a)| val(&a.vals[0], &vals) | (ai as u8) << 4);
            t.push(e);
        }
        Some(Table { pre, ins: tins, t })
    }
}

impl ProgProcess {
    pub fn new(
        nodes: Vec<ProgNode>,
        arms: Vec<ProgArm>,
        parts: Vec<ProgPart>,
        mode: DelayMode,
    ) -> ProgProcess {
        let blocks = |n: u32| (n as usize).div_ceil(64) * 32;
        let mut waits: Vec<SigRef> = Vec::new();
        let mut want = |o: &Opnd| {
            if let Opnd::Src(Src::Sig(r)) = o
                && !waits.contains(r)
            {
                waits.push(*r);
            }
        };
        for n in &nodes {
            match &n.op {
                ProgOp::Gate(_, a, b) => {
                    want(a);
                    want(b);
                }
                ProgOp::Mask(r, _) | ProgOp::Bytes(r, ..) => want(&Opnd::Src(Src::Sig(*r))),
            }
        }
        for a in &arms {
            a.cond.iter().chain(&a.vals).for_each(&mut want);
        }
        let wide = (nodes.iter())
            .map(|n| n.len)
            .chain(parts.iter().map(|p| p.dst.len))
            .max()
            .unwrap_or(0);
        let bufs = (nodes.iter())
            .map(|n| match &n.op {
                ProgOp::Gate(g, ..) if n.len > 1 && !g.rel() => vec![0; blocks(n.len)],
                _ => Vec::new(),
            })
            .collect();
        ProgProcess {
            table: Table::of(&nodes, &arms, &parts),
            check: false,
            codes: vec![0; nodes.len()],
            bufs,
            scratch: [vec![0; blocks(wide)], vec![0; blocks(wide)]],
            nodes,
            arms,
            parts,
            mode,
            waits,
        }
    }

    /// The program is folded into a table (one logic element as target, scalar nodes).
    pub fn has_table(&self) -> bool {
        self.table.is_some()
    }

    /// The same process with its program run node by node.
    pub fn without_table(mut self) -> ProgProcess {
        self.table = None;
        self
    }

    /// Each run compares the table's entry with the program run node by node (always in
    /// debug builds); a difference is an internal error.
    pub fn checked(mut self) -> ProgProcess {
        self.check = true;
        self
    }

    /// The entry of the table for the inputs now (`None`: no table): the nodes of `pre` run,
    /// each input's class, one load.
    #[inline(always)]
    fn table_entry(&mut self, ctx: &Ctx<'_>) -> Result<Option<u8>, SimError> {
        let Some(t) = &self.table else {
            return Ok(None);
        };
        for k in 0..t.pre.len() {
            let i = self.table.as_ref().map_or(0, |t| t.pre[k]);
            self.step(ctx, i as usize)?;
        }
        let Some(t) = &self.table else {
            return Ok(None);
        };
        let mut x = 0usize;
        for i in &t.ins {
            let c = match i.src {
                TableSrc::Elem(s, e) => ctx.elem_code(s, e)?,
                TableSrc::Node(j) => self.codes[j as usize],
                TableSrc::Bytes(j) => {
                    let ProgOp::Bytes(r, bytes, ne) = &self.nodes[j as usize].op else {
                        return Err(ctx.error(ErrorKind::Internal(
                            "a table input that is not a byte test (this is a bug in yavs)".into(),
                        )));
                    };
                    let e = r.range.map_or(0, |r| r.offset);
                    let Some(b) = ctx.elem_bytes(r.signal, e) else {
                        return Err(ctx.error(ErrorKind::BadRef(format!("signal {}", r.signal.0))));
                    };
                    2 + ((b == &bytes[..]) != *ne) as u8
                }
            };
            x += i.map[c as usize & 15] as usize;
        }
        Ok(Some(t.t[x]))
    }

    /// The entry the table should give, from the nodes as `run` steps them without a table.
    #[cold]
    fn stepped_entry(&mut self, ctx: &Ctx<'_>) -> Result<u8, SimError> {
        for ai in 0..self.arms.len() {
            let (cn, vn) = (
                self.arms[ai].cond_nodes.clone(),
                self.arms[ai].val_nodes.clone(),
            );
            for i in cn {
                self.step(ctx, i as usize)?;
            }
            if let Some(c) = &self.arms[ai].cond
                && self.code(ctx, c)? != 3
            {
                continue;
            }
            for i in vn {
                self.step(ctx, i as usize)?;
            }
            return Ok(self.code(ctx, &self.arms[ai].vals[0])? | (ai as u8) << 4);
        }
        Ok(NO_ARM)
    }

    /// The code of a one-element operand.
    #[inline(always)]
    fn code(&self, ctx: &Ctx<'_>, o: &Opnd) -> Result<u8, SimError> {
        match o {
            Opnd::Src(s) => s.code(ctx),
            Opnd::Node(j) => Ok(self.codes[*j as usize]),
        }
    }

    /// Run node `i` (its operands are earlier nodes, already run).
    fn step(&mut self, ctx: &Ctx<'_>, i: usize) -> Result<(), SimError> {
        let n = &self.nodes[i];
        match &n.op {
            ProgOp::Mask(r, mask) => {
                let c = ctx.elem_code(r.signal, r.range.map_or(0, |r| r.offset))?;
                self.codes[i] = 2 + ((*mask >> (c & 15)) & 1) as u8;
            }
            ProgOp::Bytes(r, bytes, ne) => {
                let e = r.range.map_or(0, |r| r.offset);
                let Some(b) = ctx.elem_bytes(r.signal, e) else {
                    return Err(ctx.error(ErrorKind::BadRef(format!("signal {}", r.signal.0))));
                };
                self.codes[i] = 2 + ((b == &bytes[..]) != *ne) as u8;
            }
            ProgOp::Gate(g, a, b) if n.len == 1 => {
                self.codes[i] = g.code(self.code(ctx, a)?, self.code(ctx, b)?);
            }
            ProgOp::Gate(g, a, b) => {
                let [sa, sb] = &mut self.scratch;
                let (lo, hi) = self.bufs.split_at_mut(i);
                let x = blocks(ctx, a, lo, sa, n.len)?;
                let y = blocks(ctx, b, lo, sb, n.len)?;
                if g.rel() {
                    self.codes[i] = g.rel_code(blocks_eq(x, y));
                } else {
                    let (x, y) = (x.as_chunks::<32>().0, y.as_chunks::<32>().0);
                    for ((o, x), y) in hi[0].as_chunks_mut::<32>().0.iter_mut().zip(x).zip(y) {
                        let v = g.block(words(x), words(y));
                        for (d, w) in o.as_chunks_mut::<8>().0.iter_mut().zip(v) {
                            *d = w.to_le_bytes();
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// The plane blocks of a longer operand: a signal is read into `scratch`, a value is its own,
/// a node is its buffer (`done` holds the buffers of the nodes before the current one).
#[inline(always)]
fn blocks<'a>(
    ctx: &Ctx<'_>,
    o: &'a Opnd,
    done: &'a [Vec<u8>],
    scratch: &'a mut [u8],
    len: u32,
) -> Result<&'a [u8], SimError> {
    match o {
        Opnd::Src(s) => s.blocks(ctx, &mut scratch[..(len as usize).div_ceil(64) * 32]),
        Opnd::Node(j) => Ok(&done[*j as usize]),
    }
}

impl Process for ProgProcess {
    fn run(&mut self, ctx: &mut Ctx<'_>) -> Result<(), SimError> {
        if let Some(e) = self.table_entry(ctx)? {
            if self.check || cfg!(debug_assertions) {
                let n = self.stepped_entry(ctx)?;
                if n != e {
                    return Err(ctx.error(ErrorKind::Internal(format!(
                        "the table of a kernel program gives entry {e:#x}, its nodes {n:#x} \
                         (this is a bug in yavs)"
                    ))));
                }
            }
            if e != NO_ARM {
                let p = &self.parts[0];
                let delay = self.arms[(e >> 4) as usize].delay;
                ctx.assign_code(p.driver, Some(p.dst), delay, e & 15, self.mode)?;
            }
            if !ctx.wait_same() {
                for r in &self.waits {
                    ctx.wait_on(*r)?;
                }
            }
            return Ok(());
        }
        for ai in 0..self.arms.len() {
            let arm = &self.arms[ai];
            let (cn, vn, delay) = (arm.cond_nodes.clone(), arm.val_nodes.clone(), arm.delay);
            if arm.cond.is_some() {
                for i in cn {
                    self.step(ctx, i as usize)?;
                }
                let Some(c) = &self.arms[ai].cond else {
                    continue;
                };
                if self.code(ctx, c)? != 3 {
                    continue;
                }
            }
            for i in vn {
                self.step(ctx, i as usize)?;
            }
            for (k, p) in self.parts.iter().enumerate() {
                let v = &self.arms[ai].vals[k];
                match p.elem {
                    crate::value::Elem::Logic if p.dst.len == 1 => {
                        let c = match v {
                            Opnd::Src(s) => s.code(ctx)?,
                            Opnd::Node(j) => self.codes[*j as usize],
                        };
                        ctx.assign_code(p.driver, Some(p.dst), delay, c, self.mode)?;
                    }
                    crate::value::Elem::Logic => {
                        let b = blocks(ctx, v, &self.bufs, &mut self.scratch[0], p.dst.len)?;
                        assign_logic(ctx, p.driver, p.dst, delay, b, self.mode)?;
                    }
                    crate::value::Elem::Bytes(w) => {
                        let Opnd::Src(Src::Sig(r)) = v else {
                            return Err(ctx.error(ErrorKind::BadRef(
                                "a computed value for a byte signal (this is a bug in yavs: \
                                 the elaborator builds them for logic signals only)"
                                    .into(),
                            )));
                        };
                        let b = &mut self.scratch[0][..p.dst.len as usize * w as usize];
                        ctx.read_into(*r, b)?;
                        ctx.assign_bytes(p.driver, Some(p.dst), delay, b, self.mode)?;
                    }
                }
            }
            break;
        }
        if !ctx.wait_same() {
            for r in &self.waits {
                ctx.wait_on(*r)?;
            }
        }
        Ok(())
    }
}

/// A process whose whole body is `x <= not x after T;` on one scalar element of a logic
/// signal (std_ulogic, bit or boolean: a clock generator): the kernel reads the element, assigns its complement and waits for it again,
/// with no process code (the elaborator recognises the shape and evaluates `T`, #440).
pub struct ToggleProcess {
    signal: SignalId,
    elem: u32,
    /// The driver of the element and the element as a range of it.
    driver: DriverId,
    range: Range,
    delay: Time,
    /// `delay` truncated to the resolution, once known (`None`: not yet).
    quantized: Option<Time>,
    mode: DelayMode,
}

impl ToggleProcess {
    pub fn new(
        signal: SignalId,
        elem: u32,
        driver: DriverId,
        delay: Time,
        mode: DelayMode,
    ) -> ToggleProcess {
        ToggleProcess {
            signal,
            elem,
            driver,
            range: Range::new(elem, 1),
            delay,
            quantized: None,
            mode,
        }
    }
}

impl Process for ToggleProcess {
    fn generator(&self) -> Option<(DriverId, Time)> {
        Some((self.driver, self.delay))
    }

    fn run(&mut self, ctx: &mut Ctx<'_>) -> Result<(), SimError> {
        let c = ctx.elem_code(self.signal, self.elem)?;
        let n = StdULogic::from_code_pub(c).not() as u8;
        let q = *self
            .quantized
            .get_or_insert_with(|| self.delay.quantize(ctx.sh.resolution));
        // A positive delay to an idle driver: one quick transaction, nothing to preempt.
        let at = ctx.sh.now.checked_add(q).ok().filter(|_| q != Time::ZERO);
        let fast = at.is_some_and(|at| ctx.assign_later(self.driver, self.elem, at, n));
        if !fast {
            ctx.assign_code(self.driver, Some(self.range), self.delay, n, self.mode)?;
        }
        if !ctx.wait_on_again(self.signal, self.range) {
            ctx.wait_on(self.signal.slice(self.elem, 1))?;
        }
        Ok(())
    }
}

/// Writes reports and textio `OUTPUT` text as a serially running process makes them, in the
/// order they would be committed in (#483). An observer offers one with
/// [`Observer::live_sink`](crate::Observer::live_sink) and then gets such reports only once,
/// here, not through `report`/`output`.
pub trait LiveSink: Send + Sync {
    fn report(&self, now: Time, delta: u32, process: &str, severity: Severity, message: &str);
    fn output(&self, bytes: &[u8]);
}

/// A buffered side effect, committed after the delta in elaboration order. The flag on a
/// report or output: already written to the live sink.
pub(crate) enum Effect {
    /// Severity, message, shown live already, the process it is reported as.
    Report(Severity, String, bool, ProcId),
    Output(Vec<u8>, bool),
    Stop(i32),
    Finish(i32),
    Op(SignalOp),
}

/// A force, release or deposit, applied in the next simulation cycle.
pub(crate) struct SignalOp {
    pub signal: SignalId,
    pub range: Range,
    pub mode: OpMode,
    /// The value for `Force` and `Deposit`.
    pub value: Option<Buf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpMode {
    Force(ForceMode),
    Release(ForceMode),
    Deposit,
}

/// A zero-delay assignment of one element to a direct driver (`DriverInfo::direct`) made in
/// this run, its `std_ulogic` code: the commit writes it to the signal (`commit_out`) instead
/// of queueing a transaction. A later assignment to the same driver in the run is another
/// entry (the last one wins, as zero-delay preemption gives); one that needs the waveform
/// moves the driver's entries there first (`Ctx::spill_out`). The entries of one driver are
/// all in `ProcState::out` or all in `outv`, so their order is kept.
#[derive(Clone, Copy)]
pub(crate) struct Out {
    pub sig: u32,
    pub slot: u32,
    pub elem: u32,
    pub code: u32,
}

/// `Out` of at most 64 elements, as plane words (bits from `len` on are zero).
#[derive(Clone, Copy)]
pub(crate) struct OutV {
    pub sig: u32,
    pub slot: u32,
    pub elem: u32,
    pub len: u32,
    pub planes: [u64; 4],
}

/// `Out` of one element of a byte signal of at most 8 bytes per element (`DriverInfo::bdirect`):
/// its bytes. The commit (`Signal::commit_bytes`) writes the driving value, the next update
/// finishes it (`Signal::finish_pend`).
#[derive(Clone, Copy)]
pub(crate) struct OutB {
    pub sig: u32,
    pub slot: u32,
    pub elem: u32,
    pub es: u32,
    pub val: [u8; 8],
}

/// What a direct driver's assignments need of its `DriverInfo`, looked up once
/// (`Ctx::direct_ref`): the facts are fixed when the simulation is built. For a plan bound to a
/// process's drivers (a record scatter), so its leaves do not look them up per drive. `logic`:
/// a direct logic driver (`assign_ref_code`, `assign_ref_planes`), else a direct byte driver
/// (`assign_ref_bytes`).
#[derive(Clone, Copy, Debug)]
pub struct DirectRef {
    pid: ProcId,
    sig: u32,
    slot: u32,
    local: u32,
    off: u32,
    len: u32,
    logic: bool,
}

/// A process with more drivers than this keeps `ProcState::marks`.
pub(crate) const MARKED_DRIVERS: usize = 4;

/// The direct-entry marks of a process with many drivers (`ProcState::marks`): the run number
/// (from 1, bumped at every resumption) and per driver (local index) `epoch << 2 | kind`.
pub(crate) struct Marks {
    pub epoch: u64,
    pub d: Vec<u64>,
}

/// Per-process state the process mutates while it runs.
#[derive(Default)]
pub(crate) struct ProcState {
    pub waveforms: Vec<Waveform>,
    pub effects: Vec<Effect>,
    /// The ranges of the coming wait, each with the edge kind its waiter is held to
    /// (`Ctx::wait_on_edge`) or `ANY_EVENT`.
    pub sens: Vec<(SignalId, Range, u8)>,
    /// The sensitivity the last commit registered.
    pub sens_prev: Vec<(SignalId, Range, u8)>,
    /// The coming wait is exactly the one `sens_prev` holds (`Ctx::wait_on_again`): `sens`
    /// stays empty and the commit takes it from `sens_prev`.
    pub again: bool,
    /// The leading ranges of `sens_prev` this wait named again so far with `sens` empty
    /// (`Ctx::wait_on_again`); all of them when `again`. The commit takes a part from
    /// `sens_prev` ahead of the ranges named after it.
    pub matched: u32,
    pub deadline: Option<Time>,
    /// The deadline of the process's queued timeout (`ProcMeta::tmo`), if one is queued. A wait
    /// with that deadline keeps it (`Ctx::wait_at`); the commit of any other wait drops it.
    pub armed: Option<Time>,
    pub timed_out: bool,
    /// Times of transactions scheduled during this run.
    pub scheduled: Vec<(Time, DriverId)>,
    /// Drivers (locals) that hold skipped unchanged assignments (`Waveform::phantom`) from
    /// this run.
    pub phantoms: Vec<u32>,
    /// The edge of the process's trigger the kernel resumes it for (`Builder::edge_trigger`:
    /// signal, element, kind; set once by `SimControl::new`) and its `edge_key` (`NO_EDGE`
    /// without one). `known` is that key for an activation a signal resumed (not a timeout or
    /// the initial run), else `NO_EDGE`: the edge then holds for the whole activation, so
    /// `Ctx::edge` of it need not look.
    pub known_edge: Option<(SignalId, u32, u8)>,
    pub known_key: u64,
    pub known: u64,
    /// The edge (`edge_key`) the coming wait resumes the process for (`Ctx::wait_edge`),
    /// `NO_EDGE` for none; the commit takes it and puts `NO_EDGE` back.
    pub wait_key: u64,
    /// The run's number (from 1, bumped at every resumption), and per driver (local index) which
    /// kind of direct entry it has in this run: `epoch << 2 | kind`, kind 1 `out`, 2 `outv`,
    /// 3 `outb`. A mark of an older run means none, so the entries need no scan and no clearing.
    /// Only for a process of more than `MARKED_DRIVERS` drivers (empty otherwise: the lists of a
    /// small process are short, scanning them is cheaper than keeping marks).
    pub marks: Option<Box<Marks>>,
    /// A one-element logic value kept for `Ctx::assign_code`.
    pub one: Option<LogicVec>,
    /// Direct transactions of this run: one element, and up to 64.
    pub out: Vec<Out>,
    pub outv: Vec<OutV>,
    pub outb: Vec<OutB>,
    /// What this run did, `ACT_*` bits; cleared at every resumption (`kernel::resumption`). The
    /// commit looks at the lists only when a bit says they may hold something.
    pub act: u8,
    /// Per driver (local index, the first `SAME_DRIVERS`): misses in a row of the skip test of
    /// its direct assignments, then the count of those made without it (`same_wanted`). Kept here,
    /// which every run writes, not in the driver's `Waveform`, which a direct assignment only
    /// reads (a store there per activation cost rtl_ff 3% of its cycles).
    pub same: [u8; SAME_DRIVERS],
    /// Assignments that took the general path of `assign` (`Stats::general_assigns`).
    pub general: u64,
    /// Some waveform of this process was ever given a transaction or a skipped assignment
    /// (`schedule`, `phantom_of`, the kernel's clock skip); never cleared. While false every
    /// waveform is idle with no phantom, and the direct paths leave out that test.
    pub waved: bool,
    /// The skip gate of compiled code (`Ctx::gate_init`), bit `k` for the `k`th driver of the
    /// machine: compiled code may compare a drive of that driver with the signal's current value
    /// and, when equal, make no call. A bit goes with the driver's first direct entry of a run;
    /// `gate_base` again at each resumption.
    ///
    /// The second word is the plan gate of compiled code: bit `n` says the kernel drivers of the
    /// `n`th record plan to ask (`Ctx::plan_gate`) have no entry in this run, and a skip of a whole
    /// record is right. Closed like the first, but not by keeping a drive in compiled code's batch:
    /// a scatter hands the batch over first.
    pub gate: [AtomicU64; 2],
    /// The drivers that can be skipped this way: direct, on a signal that allows skipping.
    pub gate_base: [u64; 2],
    /// The bits of each waveform (index into `waveforms`), 0 for none.
    pub gate_bits: Vec<[u64; 2]>,
    /// The bits of the first word that direct entries of this run took (`gate_off`), all of them
    /// when the run made entries before `gate_init`: `Ctx::gate_same` reads the gate from it.
    pub gate_taken: u64,
    /// `gate_set` was asked.
    pub gate_set: bool,
    /// For good: a direct driver of this process was given a waveform (a delay, a preemption, a
    /// skipped general assignment), or some signal was forced, released or deposited.
    pub gate_shut: bool,
    /// The plans named so far (`Ctx::plan_gate`).
    pub plans: u32,
    /// `Stats::gathers_copied`, `Stats::gathers_read`, `Stats::scatter_spared`,
    /// `Stats::scatters_compared`, `Stats::part_scatters`.
    pub gathers_copied: u64,
    pub gathers_read: u64,
    pub scatter_spared: u64,
    pub scatters_compared: u64,
    pub part_scatters: u64,
}

/// Drivers of a process with a skip-test state (`ProcState::same`); later ones always ask it.
pub(crate) const SAME_DRIVERS: usize = 8;

/// Misses in a row of the skip test of a direct driver after which it is not asked for the next
/// `256 - SAME_MISSES` assignments of the driver: its value changes at every activation (a
/// counter, a shift register), and a skip left out only costs the commit of an unchanged entry,
/// which changes nothing.
const SAME_MISSES: u8 = 8;

/// `ProcState::act`: the run set a timeout or made an effect (`deadline`, `effects`), so the
/// commit is not the usual clocked one.
pub(crate) const ACT_SLOW: u8 = 1;
/// `ProcState::act`, set when the run starts: a timeout is queued for the process or resumed it,
/// and the run has not kept it (`Ctx::wait_at` of `ProcState::armed`), so the commit must
/// drop it or queue another: not the usual clocked one.
pub(crate) const ACT_TIMER: u8 = 4;
/// `ProcState::act`: the run scheduled a transaction or made a direct entry or a phantom
/// (`scheduled`, `phantoms`, `out`, `outv`, `outb`). Every push sets it.
pub(crate) const ACT_ASSIGNED: u8 = 2;

/// `ProcState::known` when no edge is known.
pub(crate) const NO_EDGE: u64 = u64::MAX;

/// The kind of a `ProcState::sens` range that any event resumes on (`Ctx::wait_on`).
pub(crate) const ANY_EVENT: u8 = u8::MAX;

/// One word naming an edge (signal, element, kind) for the known-edge test. An element is below
/// 2^30 (a signal that large does not fit in memory); `Ctx::edge_known` of a larger one cannot
/// match a key that `SimControl::new` made.
#[inline(always)]
pub fn edge_key(signal: SignalId, elem: u32, kind: u8) -> u64 {
    u64::from(signal.0) << 32 | u64::from(elem) << 2 | u64::from(kind)
}

/// Added to the kind of an edge (`known_edge`, `Ctx::edge_to`) that is an event ending on the
/// level (`x'event and x = '1'`), not the IEEE function.
pub const EDGE_LEVEL: u8 = 2;

/// Removes every element whose key a later element has too, keeping the order of the rest.
/// Linear for the few distinct keys a loop body makes (a hash set takes over beyond that).
fn keep_last<T, K: Eq + std::hash::Hash + Copy>(v: &mut Vec<T>, key: impl Fn(&T) -> K) {
    const FEW: usize = 16;
    let (mut few, mut many) = (
        SmallVec::<[K; FEW]>::new(),
        std::collections::HashSet::new(),
    );
    let mut seen = |k: K| {
        if many.is_empty() && few.len() < FEW {
            if few.contains(&k) {
                return false;
            }
            few.push(k);
            return true;
        }
        if many.is_empty() {
            many.extend(few.iter().copied());
        }
        many.insert(k)
    };
    let mut keep = vec![false; v.len()];
    for (i, x) in v.iter().enumerate().rev() {
        keep[i] = seen(key(x));
    }
    let mut it = keep.into_iter();
    v.retain(|_| it.next().unwrap_or(true));
}

/// In `ProcState::phantoms`: a skipped assignment to a direct driver (no waveform entry).
const SKIPPED: u32 = u32::MAX;

/// The plane words of one element of code `c`.
/// The fewest one-element drives `Ctx::assign_codes_now` makes one vector entry of.
const RUN_MIN: usize = 4;

/// How many of the run's last `out` (`outb`) entries a drive to a driver that has some looks
/// through for the driver's latest one (`Ctx::redrive_out`).
const REDRIVE_SCAN: usize = 8;

/// The `n` drives `run(k)` of `Ctx::assign_codes_now` as one run within `range`: every element of
/// the run driven (a later drive of an element wins), at most 64 elements, every code a logic
/// value. `None`: anything else.
#[inline]
fn codes_run(
    n: usize,
    range: Range,
    run: &impl Fn(usize) -> (u32, u8),
) -> Option<(Range, [u64; 4])> {
    let (mut lo, mut hi) = (u32::MAX, 0);
    for k in 0..n {
        let (e, c) = run(k);
        if c >= 9 || !range.contains(Range::new(e, 1)) {
            return None;
        }
        (lo, hi) = (lo.min(e), hi.max(e));
    }
    let len = hi - lo + 1;
    if len > 64 {
        return None;
    }
    let (mut planes, mut seen) = ([0u64; 4], 0u64);
    for k in 0..n {
        let (e, c) = run(k);
        let bit = 1u64 << (e - lo);
        seen |= bit;
        for (p, w) in planes.iter_mut().enumerate() {
            *w = *w & !bit | u64::from(c >> p & 1) << (e - lo);
        }
    }
    (seen == yavs_logic::wide::nmask(len as usize)).then_some((Range::new(lo, len), planes))
}

#[inline(always)]
fn code_planes(c: u8) -> [u64; 4] {
    let c = u64::from(c);
    [c & 1, c >> 1 & 1, c >> 2 & 1, c >> 3 & 1]
}

impl ProcState {
    /// A transaction of driver `d` at `at` for the kernel's queue: the process is no longer quiet.
    #[inline(always)]
    fn schedule(&mut self, at: Time, d: DriverId) {
        self.waved = true;
        self.scheduled.push((at, d));
    }

    /// Driver `local` holds skipped assignments of this run (`Waveform::phantom`).
    #[inline(always)]
    fn phantom_of(&mut self, local: u32) {
        self.waved = true;
        self.phantoms.push(local);
    }

    /// Driver `local` makes a direct entry: no compiled skip of it for the rest of the run (`gate`).
    #[inline(always)]
    fn gate_off(&mut self, local: u32) {
        if let Some(&[a, b]) = self.gate_bits.get(local as usize) {
            self.gate_taken |= a;
            *self.gate[0].get_mut() &= !a;
            *self.gate[1].get_mut() &= !b;
        }
    }

    /// No compiled skip for good (`gate_shut`).
    pub(crate) fn shut_gate(&mut self) {
        self.gate_shut = true;
        self.gate_base = [0; 2];
        *self.gate[0].get_mut() = 0;
        *self.gate[1].get_mut() = 0;
    }

    /// Whether waveform `local` is idle with no phantom; `waved` false says so with no load.
    #[inline(always)]
    fn calm(&self, local: usize) -> bool {
        if !self.waved {
            debug_assert!(
                self.waveforms
                    .get(local)
                    .is_none_or(|w| w.idle() && w.phantom.is_empty()),
                "stale ProcState::waved"
            );
            return true;
        }
        self.waveforms
            .get(local)
            .is_some_and(|w| w.idle() && w.phantom.is_empty())
    }

    /// Whether to ask the skip test of an assignment to direct driver `local`: not while its
    /// tests keep missing (`SAME_MISSES`). The test's answer goes to `same_seen`.
    #[inline(always)]
    fn same_wanted(&mut self, local: u32) -> bool {
        match self.same.get_mut(local as usize) {
            Some(s) if *s >= SAME_MISSES => {
                *s = s.wrapping_add(1);
                false
            }
            _ => true,
        }
    }

    /// Notes the answer `same` of the skip test of driver `local` and returns it.
    #[inline(always)]
    fn same_seen(&mut self, local: u32, same: bool) -> bool {
        if let Some(s) = self.same.get_mut(local as usize) {
            *s = if same { 0 } else { *s + 1 };
        }
        same
    }

    /// The summary flags say what the lists hold (a flag may be set with its lists empty, not the
    /// other way round).
    #[inline(always)]
    pub fn check_flags(&self) {
        debug_assert!(
            self.act & ACT_SLOW != 0 || (self.deadline.is_none() && self.effects.is_empty()),
            "ACT_SLOW missing"
        );
        debug_assert!(
            self.act & ACT_ASSIGNED != 0
                || (self.scheduled.is_empty()
                    && self.phantoms.is_empty()
                    && self.out.is_empty()
                    && self.outv.is_empty()
                    && self.outb.is_empty()),
            "ACT_ASSIGNED missing"
        );
        debug_assert!(!self.again || self.sens.is_empty(), "again with sens");
        debug_assert!(
            self.waved
                || self
                    .waveforms
                    .iter()
                    .all(|w| w.idle() && w.phantom.is_empty()),
            "stale ProcState::waved"
        );
    }

    /// End of a run: whether skipped assignments are left, which the kernel must replace by an
    /// empty delta.
    pub fn take_phantoms(&mut self) -> bool {
        let mut any = false;
        for l in self.phantoms.drain(..) {
            if l == SKIPPED {
                any = true;
                continue;
            }
            let p = &mut self.waveforms[l as usize].phantom;
            any |= !p.is_empty();
            p.clear();
        }
        any
    }
}

pub(crate) struct DriverInfo {
    pub owner: ProcId,
    /// Index into the owner's `ProcState::waveforms`.
    pub local: u32,
    pub signal: SignalId,
    pub range: Range,
    /// Index into the signal's source list.
    pub slot: u32,
    /// The driver is the only source of its elements of a logic signal with no port, group,
    /// guard or resolution function (`SimControl::new`): its zero-delay quick transactions go
    /// straight to the signal at commit (`SimControl::direct`), not through the queue.
    pub direct: bool,
    /// The driver is the only source of its elements of a byte signal (an enumeration, an
    /// integer, a boolean, a real, a time of at most 8 bytes) with no port, group, guard or
    /// resolution function: its zero-delay one-element assignments are `OutB` entries
    /// committed like `Out` ones.
    pub bdirect: bool,
}

/// Read-only kernel state shared by all processes running in a delta.
pub(crate) struct Shared<'a> {
    pub now: Time,
    pub delta: u32,
    pub cycle: u64,
    pub resolution: Unit,
    pub stop_severity: Severity,
    pub signals: &'a [Signal],
    /// Record images (`image.rs`); none where no process runs.
    pub images: Option<&'a crate::image::Images>,
    pub drivers: &'a [DriverInfo],
    pub names: &'a [String],
    /// Where a live process (`Ctx::live`) writes its reports.
    pub live: Option<&'a dyn LiveSink>,
    /// `Interrupt` of the simulation (`Ctx::stop_requested`).
    pub interrupt: &'a std::sync::atomic::AtomicU8,
}

/// What a running process sees: current-cycle signal values, its own drivers and its own
/// effect buffer.
pub struct Ctx<'a> {
    pub(crate) sh: &'a Shared<'a>,
    pub(crate) pid: ProcId,
    pub(crate) st: &'a mut ProcState,
    /// The process runs where its reports may go straight to `Shared::live`: nothing that
    /// commits before them is still unwritten.
    pub(crate) live: bool,
}

impl<'a> Ctx<'a> {
    /// The bytes of record image `id` (`image.rs`), for as long as the run phase lasts.
    #[inline(always)]
    pub fn image(&self, id: u32) -> Option<&'a [u8]> {
        let sh: &'a Shared<'a> = self.sh;
        Some(&*sh.images?.list.get(id as usize)?.bytes)
    }
}

impl Ctx<'_> {
    /// What makes up the value of signal `s` now (a debugger stopped inside a process).
    pub fn sources(&self, s: SignalId) -> Option<crate::SignalSources> {
        let g = self.sh.signals.get(s.0 as usize)?;
        Some(crate::kernel::signal_sources(
            g,
            s,
            self.sh.drivers,
            self.sh.now,
        ))
    }

    #[inline]
    pub fn now(&self) -> Time {
        self.sh.now
    }

    #[inline]
    pub fn delta(&self) -> u32 {
        self.sh.delta
    }

    /// `Config::stop_severity`: a report at this severity ends the simulation after the
    /// current cycle, so the process should not execute past it.
    #[inline]
    pub fn stop_severity(&self) -> Severity {
        self.sh.stop_severity
    }

    #[inline]
    pub fn process(&self) -> ProcId {
        self.pid
    }

    /// The name of the running process, as its reports print it.
    pub fn process_name(&self) -> &str {
        &self.sh.names[self.pid.0 as usize]
    }

    /// `Interrupt::stop` was called (Ctrl-C): a process that never suspends polls it at the
    /// jump back of its loop, because the kernel only looks between cycles.
    #[inline]
    pub fn stop_requested(&self) -> bool {
        crate::kernel::Interrupt::stopped(self.sh.interrupt)
    }

    /// The flag byte `stop_requested` reads (`Interrupt::STOP` set: stop), for compiled code that
    /// polls it itself. Valid for the whole run.
    #[inline]
    pub fn interrupt_flags(&self) -> *const u8 {
        self.sh.interrupt.as_ptr()
    }

    /// An error with this process, time and delta attached. The interpreter adds its call
    /// stack to `trace`.
    pub fn error(&self, kind: ErrorKind) -> SimError {
        let mut e = SimError::at(kind, self.sh.now, self.sh.delta);
        e.process = Some((self.pid, self.sh.names[self.pid.0 as usize].clone()));
        e
    }

    #[inline(always)]
    fn sig(&self, r: impl Into<SigRef>) -> Result<(&Signal, Range), SimError> {
        check_ref(self.sh.signals, r.into()).map_err(|k| self.error(k))
    }

    /// Current value of a byte signal.
    #[inline]
    pub fn value(&self, r: impl Into<SigRef>) -> Result<&[u8], SimError> {
        let (s, r) = self.sig(r)?;
        s.cur
            .bytes(r.offset as usize, r.len as usize)
            .ok_or_else(|| {
                self.error(ErrorKind::BadRef(format!(
                    "{} holds logic values, read it with logic()",
                    s.name
                )))
            })
    }

    /// The current value of `r` read in place (see `Hook::view`).
    pub fn view(&self, r: impl Into<SigRef>) -> Result<crate::kernel::SigView<'_>, SimError> {
        let (s, r) = self.sig(r)?;
        Ok(crate::kernel::SigView {
            buf: &s.cur,
            off: r.offset as usize,
            len: r.len as usize,
        })
    }

    /// Current value of a logic signal.
    pub fn logic(&self, r: impl Into<SigRef>) -> Result<LogicVec, SimError> {
        let (s, r) = self.sig(r)?;
        match s.cur.extract(r.offset as usize, r.len as usize).to_value() {
            Value::Logic(l) => Ok(l),
            Value::Bytes(_) => Err(self.error(ErrorKind::BadRef(format!(
                "{} holds bytes, read it with value()",
                s.name
            )))),
        }
    }

    /// Current value of `r` copied into `out` without allocating: the bytes of a byte signal,
    /// or the bit-plane blocks of a logic signal (four little-endian `u64` planes per 64
    /// elements, unused bits zero, as `LogicVec`'s blocks). `out` must be exactly that size.
    #[inline(always)]
    pub fn read_into(&self, r: impl Into<SigRef>, out: &mut [u8]) -> Result<(), SimError> {
        let (s, r) = self.sig(r)?;
        // A logic value of one word (a register read): copied here, no call.
        if let (Buf::Planes { b, .. }, Ok(dst)) = (&s.cur, <&mut [u8; 32]>::try_from(&mut *out))
            && (1..=64).contains(&r.len)
        {
            let w = yavs_logic::wide::get_block(b, r.offset as usize, r.len as usize);
            for (d, x) in dst.as_chunks_mut::<8>().0.iter_mut().zip(w) {
                *d = x.to_le_bytes();
            }
            return Ok(());
        }
        self.read_slow(s, r, out)
    }

    #[inline(never)]
    fn read_slow(&self, s: &Signal, r: Range, out: &mut [u8]) -> Result<(), SimError> {
        if s.cur.write_to(r.offset as usize, r.len as usize, out) {
            return Ok(());
        }
        Err(self.error(ErrorKind::BadRef(format!(
            "{}: a {}-byte buffer for {} elements",
            s.name,
            out.len(),
            r.len
        ))))
    }

    /// `'event`: an event on any element in this cycle.
    #[inline]
    pub fn event(&self, r: impl Into<SigRef>) -> Result<bool, SimError> {
        let (s, r) = self.sig(r)?;
        Ok(s.event_in(r, self.sh.cycle))
    }

    /// `'active`.
    pub fn active(&self, r: impl Into<SigRef>) -> Result<bool, SimError> {
        let (s, r) = self.sig(r)?;
        Ok(s.active_in(r, self.sh.cycle))
    }

    /// `'last_event`: time since the most recent event, `TIME'HIGH` if none.
    pub fn last_event(&self, r: impl Into<SigRef>) -> Result<Time, SimError> {
        let (s, r) = self.sig(r)?;
        self.history(s, r, false)?;
        Ok(s.last_event(r, self.sh.now))
    }

    /// A lean signal (`Builder::lean_events`) cannot answer `'last_event` or `'last_value` of a
    /// range that is not whole blocks: the elaborator found no such use, so this is a bug.
    fn history(&self, s: &Signal, r: Range, last_value: bool) -> Result<(), SimError> {
        s.check_history("a history attribute");
        if s.history_exact(r, last_value) {
            return Ok(());
        }
        Err(self.error(ErrorKind::Internal(format!(
            "'{} of elements {}..{} of signal {}, which keeps only each block's last event \
             (this is a bug in yavs: the use was not found at elaboration)",
            if last_value {
                "last_value"
            } else {
                "last_event"
            },
            r.offset,
            r.end(),
            s.name
        ))))
    }

    /// `'last_active`.
    pub fn last_active(&self, r: impl Into<SigRef>) -> Result<Time, SimError> {
        let (s, r) = self.sig(r)?;
        Ok(s.last_active(r, self.sh.now))
    }

    /// `'last_value` of the range as a whole.
    pub fn last_value(&self, r: impl Into<SigRef>) -> Result<Value, SimError> {
        let (s, r) = self.sig(r)?;
        self.history(s, r, true)?;
        Ok(s.last_value_of(r).to_value())
    }

    /// `'last_value` of one element of a logic signal as its `std_ulogic` code, without building
    /// a value (the element's own history is all there is to a single element, so this is
    /// [`Ctx::last_value`]); `None` where that does not apply (more or fewer elements, a signal
    /// that holds bytes), and the caller reads the value.
    #[inline]
    pub fn last_code(&self, r: impl Into<SigRef>) -> Result<Option<u8>, SimError> {
        let (s, r) = self.sig(r)?;
        if r.len != 1 {
            return Ok(None);
        }
        self.history(s, r, true)?;
        Ok(s.last_value.planes_code(r.offset as usize))
    }

    /// The first element of `r` of a logic signal as a `std_ulogic` code, its current value or
    /// (`last`) its `'last_value`, without allocating; `None` for a null range.
    #[inline(always)]
    pub fn first_code(&self, r: impl Into<SigRef>, last: bool) -> Result<Option<u8>, SimError> {
        let (s, r) = self.sig(r)?;
        if r.len == 0 {
            return Ok(None);
        }
        if !last && let Some(c) = s.mirrored_code(r.offset as usize) {
            return Ok(Some(c));
        }
        if last {
            s.check_history("'last_value");
        }
        let b = if last { &s.last_value } else { &s.cur };
        match b.planes_code(r.offset as usize) {
            Some(c) => Ok(Some(c)),
            None => Err(self.error(ErrorKind::BadRef(format!(
                "{} holds bytes, read it with value()",
                s.name
            )))),
        }
    }

    /// The current `std_ulogic` code of element `e` of logic signal `s`: `first_code` of a
    /// one-element reference with the checks of a lone element.
    #[inline(always)]
    pub fn elem_code(&self, s: SignalId, e: u32) -> Result<u8, SimError> {
        if let Some(sig) = self.sh.signals.get(s.0 as usize)
            && let Some(c) = sig.mirrored_code(e as usize)
        {
            return Ok(c);
        }
        // The error cases (a bad reference, a byte signal) are the general path's.
        match self.first_code(s.slice(e, 1), false)? {
            Some(c) => Ok(c),
            None => Err(self.error(ErrorKind::BadRef("null range".into()))),
        }
    }

    /// The bytes of the current value of element `e` of byte signal `s`; `None` for a logic
    /// signal or an element out of range (the general `value` reports those).
    #[inline(always)]
    pub fn elem_bytes(&self, s: SignalId, e: u32) -> Option<&[u8]> {
        let sig = self.sh.signals.get(s.0 as usize)?;
        if e >= sig.ty.len {
            return None;
        }
        sig.cur.bytes(e as usize, 1)
    }

    /// The bytes of the `std_ulogic` codes of the current value of logic signal `s`, one per
    /// element, as a pointer and the number of elements, for compiled code that reads them
    /// itself. `None` for a signal that keeps no codes (bytes, over `CODES_MAX` elements, or one `Builder::no_codes` named).
    /// The pointer stays valid for the whole simulation; the bytes change only in the update
    /// phase, while no process runs.
    #[inline]
    pub fn code_view(&self, s: SignalId) -> Option<(*const u8, usize)> {
        let sig = self.sh.signals.get(s.0 as usize)?;
        sig.codes_view()
    }

    /// The event stamps of signal `s` (`Signal::event_view`) for `'event` and `rising_edge` of
    /// compiled code.
    #[inline]
    pub fn event_view(&self, s: SignalId) -> Option<*const u64> {
        self.sh.signals.get(s.0 as usize)?.event_view()
    }

    /// The plane blocks of the current value of signal `s` and its element count
    /// (`Signal::planes_view`).
    #[inline]
    pub fn planes_view(&self, s: SignalId) -> Option<(*const yavs_logic::Block, usize)> {
        self.sh.signals.get(s.0 as usize)?.planes_view()
    }

    /// The leaves written into image `id` so far.
    pub fn image_writes(&self, id: u32) -> u64 {
        self.sh
            .images
            .and_then(|i| i.list.get(id as usize))
            .map_or(0, |i| i.writes)
    }

    /// This process copies image `id` no more (`image.rs`).
    pub fn image_release(&self, id: u32) {
        if let Some(i) = self.sh.images {
            i.release(id);
        }
    }

    /// Ask for an image of `spec`: there from the next run phase on (`image_id`).
    pub fn image_ask(&self, spec: crate::image::ImageSpec) {
        if let Some(i) = self.sh.images {
            i.ask(spec);
        }
    }

    /// The image of `spec` if it was made (`NO_IMAGE`: it cannot have one).
    pub fn image_id(&self, spec: &crate::image::ImageSpec) -> Option<u32> {
        self.sh.images?.find(spec)
    }

    /// Whether `d` is this process's direct driver of elements `r` of `s`, on a signal that allows
    /// skipping an assignment of the value it holds. Fixed when the simulation is built.
    pub fn drive_skip_ok(&self, d: DriverId, s: SignalId, r: Range) -> bool {
        self.sh.drivers.get(d.0 as usize).is_some_and(|i| {
            (i.direct || i.bdirect)
                && i.owner == self.pid
                && i.signal == s
                && i.range.contains(r)
                && self.sh.signals[s.0 as usize].skip_ok
        })
    }

    /// Whether assigning `ds` (each `drive_skip_ok`) what their signals hold changes nothing now:
    /// no entry of this run, nothing pending, and no force or deposit that makes the current value
    /// differ from the driving one.
    #[inline]
    pub fn drive_clean(&self, ds: &[DriverId]) -> bool {
        ds.iter().all(|d| {
            let info = &self.sh.drivers[d.0 as usize];
            let s = &self.sh.signals[info.signal.0 as usize];
            self.st.calm(info.local as usize)
                && !s.exact
                && s.force_eff.is_none()
                && s.force_drv.is_none()
                && !self.direct_entries(info)
        })
    }

    /// Whether `bit` of the plan gate (`Ctx::plan_gate`) is open: then `drive_clean` holds for the
    /// drivers of its plan, since everything that makes it false takes the bit.
    #[inline(always)]
    pub fn plan_open(&self, bit: u64) -> bool {
        self.st.gate[1].load(std::sync::atomic::Ordering::Relaxed) & bit != 0
    }

    /// Count a whole record scatter compiled code compared run by run (`Stats::scatters_compared`).
    #[inline(always)]
    pub fn note_compared(&mut self) {
        self.st.scatters_compared += 1;
    }

    /// Count a part of a record signal compiled code drove with no host (`Stats::part_scatters`).
    #[inline(always)]
    pub fn note_part(&mut self) {
        self.st.part_scatters += 1;
    }

    /// Count the leaves a compare spared a whole record scatter (`Stats::scatter_spared`).
    #[inline(always)]
    pub fn note_spared(&mut self, leaves: u32) {
        self.st.scatter_spared += u64::from(leaves);
    }

    /// Count a whole record gather (`Stats::gathers_copied`, `Stats::gathers_read`).
    #[inline(always)]
    pub fn note_gather(&mut self, copied: bool) {
        if copied {
            self.st.gathers_copied += 1;
        } else {
            self.st.gathers_read += 1;
        }
    }

    /// Count whole record gathers compiled code copied from an image by itself.
    pub fn note_gathers(&mut self, copied: u64) {
        self.st.gathers_copied += copied;
    }

    /// The plane blocks of the current value of logic signal `s` and its element count: whole
    /// record packs are read from them a block at a time (#686).
    #[inline]
    pub fn planes(&self, s: SignalId) -> Option<(&[yavs_logic::Block], u32)> {
        match &self.sh.signals.get(s.0 as usize)?.cur {
            crate::value::Buf::Planes { len, b } => Some((b, *len as u32)),
            _ => None,
        }
    }

    /// The bytes of the current value of signal `s`, the element size and the element count
    /// (`Signal::bytes_view`).
    #[inline]
    pub fn bytes_view(&self, s: SignalId) -> Option<(*const u8, usize, usize)> {
        self.sh.signals.get(s.0 as usize)?.bytes_view()
    }

    /// The plane block of the `'last_value` of signal `s` (`Signal::last_view`).
    #[inline]
    pub fn last_view(&self, s: SignalId) -> Option<*const yavs_logic::Block> {
        self.sh.signals.get(s.0 as usize)?.last_view()
    }

    /// The number of the current simulation cycle (an event stamp equal to it is an event now).
    #[inline]
    pub fn cycle(&self) -> u64 {
        self.sh.cycle
    }

    /// The bytes of `code_view(s)` that may be read (`Signal::codes_cap`), 0 without codes.
    #[inline]
    pub fn code_cap(&self, s: SignalId) -> usize {
        self.sh
            .signals
            .get(s.0 as usize)
            .map_or(0, |sig| sig.codes_cap())
    }

    /// The edge the kernel resumed this process for in this activation as an `edge_key`
    /// (`u64::MAX`: none).
    #[inline]
    pub fn resumed_edge_key(&self) -> u64 {
        self.st.known
    }

    /// The edge the kernel resumed this process for in this activation (signal, element,
    /// kind: `rising`, plus [`EDGE_LEVEL`] for an event ending on the level), if `Ctx::edge`
    /// or `Ctx::edge_by` of that kind takes it as held.
    #[inline(always)]
    pub fn known_edge(&self) -> Option<(SignalId, u32, u8)> {
        self.st.known_edge.filter(|_| self.st.known != NO_EDGE)
    }

    /// `rising_edge` / `falling_edge` of the first element of a logic signal range: an event
    /// in this cycle, `To_X01` of the current value the new level and `To_X01` of the
    /// `'last_value` the old one; `None` for a null range. One reference check instead of
    /// the three of `event` and two `first_code`.
    #[inline(always)]
    pub fn edge(&self, r: impl Into<SigRef>, rising: bool) -> Result<Option<bool>, SimError> {
        self.edge_kind(r.into(), u8::from(rising))
    }

    /// The edge test `code` of the first element of a logic signal range: bit 0 rising, plus
    /// [`EDGE_LEVEL`] for `x'event and x = '1'` / `'0'` (an event in this cycle and that level
    /// now, whatever it was before; also BIT and BOOLEAN) instead of the IEEE function
    /// ([`Ctx::edge`]). `None` for a null range.
    #[inline(always)]
    pub fn edge_by(&self, r: impl Into<SigRef>, code: u8) -> Result<Option<bool>, SimError> {
        self.edge_kind(r.into(), code)
    }

    /// Whether the kernel resumed this process for the edge `kind` of element `elem` of
    /// `signal` (`known_edge`): then it holds.
    #[inline(always)]
    pub fn edge_known(&self, signal: SignalId, elem: u32, kind: u8) -> bool {
        self.st.known == edge_key(signal, elem, kind)
    }

    #[inline(always)]
    fn edge_kind(&self, r: SigRef, kind: u8) -> Result<Option<bool>, SimError> {
        if let Some(x) = r.range
            && x.len == 1
            && self.edge_known(r.signal, x.offset, kind)
        {
            return Ok(Some(true));
        }
        self.edge_slow(r, kind)
    }

    #[inline(never)]
    fn edge_slow(&self, r: SigRef, kind: u8) -> Result<Option<bool>, SimError> {
        let (s, r) = self.sig(r)?;
        if r.len == 0 {
            return Ok(None);
        }
        let i = r.offset as usize;
        if !s.event_in(Range::new(r.offset, 1), self.sh.cycle) {
            return Ok(Some(false));
        }
        if matches!(s.cur, Buf::Bytes { .. }) {
            return Err(self.error(ErrorKind::BadRef(format!(
                "{} holds bytes, read it with value()",
                s.name
            ))));
        }
        let rising = kind & 1 != 0;
        if kind & EDGE_LEVEL != 0 {
            let end = if rising {
                StdULogic::One
            } else {
                StdULogic::Zero
            };
            return Ok(Some(s.cur_code(i) == end as u8));
        }
        let x01 = |c: u8| match c {
            c if c == StdULogic::One as u8 || c == StdULogic::H as u8 => Some(true),
            c if c == StdULogic::Zero as u8 || c == StdULogic::L as u8 => Some(false),
            _ => None,
        };
        Ok(Some(
            x01(s.cur_code(i)) == Some(rising) && x01(s.last_value.code(i)) == Some(!rising),
        ))
    }

    fn own(&self, d: DriverId) -> Result<&DriverInfo, SimError> {
        let fail = |m: &str| self.error(ErrorKind::InvalidAssign(m.into()));
        let info = self
            .sh
            .drivers
            .get(d.0 as usize)
            .ok_or_else(|| fail("no such driver"))?;
        if info.owner != self.pid {
            return Err(fail("driver belongs to another process"));
        }
        Ok(info)
    }

    /// Move this run's direct transactions of driver `d` (`Out`) into its waveform, in order,
    /// for an assignment that preempts or inspects pending transactions.
    pub(crate) fn spill_out(&mut self, d: DriverId) {
        if self.st.out.is_empty() && self.st.outv.is_empty() && self.st.outb.is_empty() {
            return;
        }
        let Some(info) = self.sh.drivers.get(d.0 as usize) else {
            return;
        };
        let key = (info.signal.0, info.slot);
        if self.st.marks.is_some() {
            if !self.direct_entries(info) {
                return;
            }
            // All of the driver's entries move to its waveform now.
            if let Some(m) = &mut self.st.marks {
                m.d[info.local as usize] = 0;
            }
        }
        // The entries of a byte driver (all of its entries are in `outb`).
        if self.st.outb.iter().any(|o| (o.sig, o.slot) == key) {
            let (local, now) = (info.local as usize, self.sh.now);
            let mut moved: SmallVec<[(Range, u32, [u8; 8]); 2]> = SmallVec::new();
            self.st.outb.retain(|o| {
                let hit = (o.sig, o.slot) == key;
                if hit {
                    moved.push((Range::new(o.elem, 1), o.es, o.val));
                }
                !hit
            });
            for (r, es, val) in moved {
                let value = Buf::Bytes {
                    es: es as usize,
                    data: smallvec::SmallVec::from_slice(&val[..es as usize]),
                };
                let mut t = TxnList::new();
                t.push(Txn {
                    time: now,
                    range: r,
                    value: Some(value),
                });
                self.st.waved = true;
                self.st.shut_gate();
                self.st.waveforms[local].schedule(r, None, &mut t);
                self.st.act |= ACT_ASSIGNED;
                self.st.schedule(now, d);
            }
            return;
        }
        let mut moved: SmallVec<[(Range, [u64; 4]); 2]> = SmallVec::new();
        self.st.out.retain(|o| {
            let c = u64::from(o.code);
            let hit = (o.sig, o.slot) == key;
            if hit {
                let planes = [c & 1, c >> 1 & 1, c >> 2 & 1, c >> 3 & 1];
                moved.push((Range::new(o.elem, 1), planes));
            }
            !hit
        });
        self.st.outv.retain(|o| {
            let hit = (o.sig, o.slot) == key;
            if hit {
                moved.push((Range::new(o.elem, o.len), o.planes));
            }
            !hit
        });
        let (local, now) = (info.local as usize, self.sh.now);
        for (r, planes) in moved {
            let value = Buf::Planes {
                len: r.len as usize,
                b: smallvec::smallvec![planes],
            };
            let mut t = TxnList::new();
            t.push(Txn {
                time: now,
                range: r,
                value: Some(value),
            });
            // Transport: a transaction at `now` replaces the earlier ones at `now`.
            self.st.waved = true;
            self.st.shut_gate();
            self.st.waveforms[local].schedule(r, None, &mut t);
            self.st.act |= ACT_ASSIGNED;
            self.st.schedule(now, d);
        }
    }

    /// `'driving`: false if any element of this process's driver is disconnected.
    #[inline]
    pub fn driving(&self, d: DriverId) -> Result<bool, SimError> {
        let info = self.own(d)?;
        let slot = &self.sh.signals[info.signal.0 as usize].drivers[info.slot as usize];
        Ok(slot
            .off
            .as_ref()
            .is_none_or(|off| off.iter().all(|&w| w == 0)))
    }

    /// `'driving_value`: the current value of this process's driver. An error while the driver
    /// is disconnected (LRM 16.2.4).
    pub fn driving_value(&self, d: DriverId) -> Result<Value, SimError> {
        self.driving_value_of(d, None)
    }

    /// [`Ctx::driving`] of elements `target` of driver `d` (the whole driver when `None`).
    pub fn driving_of(&self, d: DriverId, target: Option<Range>) -> Result<bool, SimError> {
        let (_, r) = self.target(d, target)?;
        let info = self.own(d)?;
        let slot = &self.sh.signals[info.signal.0 as usize].drivers[info.slot as usize];
        Ok(slot.off.as_ref().is_none_or(|off| {
            r.elems()
                .all(|e| crate::value::bits(off, e - info.range.offset as usize, 1) == 0)
        }))
    }

    /// [`Ctx::driving_value`] of elements `target` of driver `d` (the whole driver when `None`).
    pub fn driving_value_of(&self, d: DriverId, target: Option<Range>) -> Result<Value, SimError> {
        if !self.driving_of(d, target)? {
            return Err(self.error(ErrorKind::Runtime(
                "'driving_value of a disconnected driver".into(),
            )));
        }
        let info = self.own(d)?;
        let s = &self.sh.signals[info.signal.0 as usize];
        let v = if s.lag && (info.direct || info.bdirect) {
            let r = info.range;
            s.driving
                .extract(r.offset as usize, r.len as usize)
                .to_value()
        } else {
            s.drivers[info.slot as usize].value.to_value()
        };
        let (_, r) = self.target(d, target)?;
        if r == info.range {
            return Ok(v);
        }
        let (at, n) = ((r.offset - info.range.offset) as usize, r.len as usize);
        Ok(match v {
            Value::Logic(l) => Value::Logic(l.slice(at, n)),
            Value::Bytes(b) => {
                let es = b.len() / info.range.len.max(1) as usize;
                Value::Bytes(b[at * es..(at + n) * es].to_vec())
            }
        })
    }

    /// `now + delay` after truncating `delay` to the resolution limit.
    pub fn after(&self, delay: Time) -> Result<Time, SimError> {
        let delay = delay.quantize(self.sh.resolution);
        let base = self.sh.now;
        base.checked_add(delay)
            .map_err(|_| self.error(ErrorKind::TimeOverflow { base, delay }))
    }

    /// Signal assignment through driver `d` to elements `target` (the whole driver when
    /// `None`). `waveform` holds `(delay, value)` pairs in ascending delay order, each value
    /// covering `target`.
    pub fn assign<'v, V: Into<ValueRef<'v>> + Copy>(
        &mut self,
        d: DriverId,
        target: Option<Range>,
        waveform: &[(Time, V)],
        mode: DelayMode,
    ) -> Result<(), SimError> {
        if let [(delay, v)] = waveform
            && let ValueRef::Logic(l) = (*v).into()
            && let [p] = l.repr().blocks()
            && self.assign_planes_fast(d, target, *delay, *p, Some(l.len() as u32), mode)
        {
            return Ok(());
        }
        self.st.general += 1;
        self.spill_out(d);
        let (sig, r) = self.target(d, target)?;
        let elem = self.sh.signals[sig].ty.elem;
        let local = self.own(d)?.local as usize;
        if let [(delay, v)] = waveform
            && *delay == Time::ZERO
            && match mode {
                DelayMode::Transport => true,
                DelayMode::Inertial { reject } => reject.is_none_or(|t| t == Time::ZERO),
            }
            && self.unchanged(sig, d, r, (*v).into())
        {
            self.shut_direct(d);
            if self.st.waveforms[local].phantom.is_empty() {
                self.st.act |= ACT_ASSIGNED;
                self.st.phantom_of(local as u32);
            }
            self.st.waveforms[local].phantom.push(r);
            return Ok(());
        }
        // Zero delay, nothing pending or skipped on the driver: nothing to preempt, so the
        // transaction is appended as it is.
        if let [(delay, v)] = waveform
            && *delay == Time::ZERO
            && r.len > 0
            && match mode {
                DelayMode::Transport => true,
                DelayMode::Inertial { reject } => reject.is_none_or(|t| t == Time::ZERO),
            }
            && self.st.waveforms[local].idle()
            && self.st.waveforms[local].phantom.is_empty()
        {
            let n = r.len as usize;
            let buf = match self.st.waveforms[local].spare.pop() {
                Some(mut b) => b.refill(elem, n, (*v).into()).map(|()| b),
                None => Buf::from_ref(elem, n, (*v).into()),
            }
            .map_err(|m| self.error(ErrorKind::InvalidAssign(m)))?;
            let now = self.sh.now;
            self.st.waved = true;
            self.shut_direct(d);
            self.st.waveforms[local].pending.push(Txn {
                time: now,
                range: r,
                value: Some(buf),
            });
            self.st.act |= ACT_ASSIGNED;
            self.st.schedule(now, d);
            return Ok(());
        }
        let mut new = TxnList::new();
        for &(delay, v) in waveform {
            let (n, v) = (r.len as usize, v.into());
            let buf = match self.st.waveforms[local].spare.pop() {
                Some(mut b) => b.refill(elem, n, v).map(|()| b),
                None => Buf::from_ref(elem, n, v),
            }
            .map_err(|m| self.error(ErrorKind::InvalidAssign(m)))?;
            self.push_txn(&mut new, r, delay, Some(buf))?;
        }
        self.schedule(d, r, &mut new, mode)
    }

    /// `assign` of one `std_ulogic` code (`std_ulogic'pos`) with one waveform element: the
    /// scalar case without building a value or a waveform list.
    #[inline]
    pub fn assign_code(
        &mut self,
        d: DriverId,
        target: Option<Range>,
        delay: Time,
        code: u8,
        mode: DelayMode,
    ) -> Result<(), SimError> {
        if self.assign_code_fast(d, target, delay, code, mode) {
            return Ok(());
        }
        self.assign_code_slow(d, target, delay, code, mode)
    }

    #[inline(never)]
    fn assign_code_slow(
        &mut self,
        d: DriverId,
        target: Option<Range>,
        delay: Time,
        code: u8,
        mode: DelayMode,
    ) -> Result<(), SimError> {
        let mut one = self
            .st
            .one
            .take()
            .unwrap_or_else(|| LogicVec::new(1, StdULogic::U));
        one.set(0, StdULogic::from_code_pub(code));
        let r = self.assign(d, target, &[(delay, &one)], mode);
        self.st.one = Some(one);
        r
    }

    /// The common scalar case of `assign_code` in one pass: a zero-delay assignment of one
    /// element to a driver with nothing pending (and nothing skipped) has nothing to preempt,
    /// so the transaction is appended as it is. False when the general path must run (it also
    /// produces every error).
    #[inline(always)]
    fn assign_code_fast(
        &mut self,
        d: DriverId,
        target: Option<Range>,
        delay: Time,
        code: u8,
        mode: DelayMode,
    ) -> bool {
        let Some(info) = self.sh.drivers.get(d.0 as usize) else {
            return false;
        };
        let r = target.unwrap_or(info.range);
        let at = self.fast_time(delay, mode);
        if at.is_none()
            || code >= 9
            || info.owner != self.pid
            || r.len != 1
            || !info.range.contains(r)
        {
            return false;
        }
        if !self.st.calm(info.local as usize) {
            let w = &self.st.waveforms[info.local as usize];
            let again = w.idle() && !info.direct && at == Some(self.sh.now);
            return again && self.skip_again(d, r, code_planes(code));
        }
        let now = self.sh.now;
        let at = at.unwrap_or(now);
        if at > now {
            // A delayed assignment to a driver with nothing pending has nothing to preempt.
            if (info.direct && self.direct_entries(info))
                || !matches!(
                    self.sh.signals[info.signal.0 as usize].ty.elem,
                    crate::value::Elem::Logic
                )
            {
                return false;
            }
            if info.direct {
                self.st.shut_gate();
            }
            let w = &mut self.st.waveforms[info.local as usize];
            w.quick = Some(Quick {
                time: at,
                elem: r.offset,
                code,
            });
            self.st.act |= ACT_ASSIGNED;
            self.st.schedule(at, d);
            return true;
        }
        if info.direct {
            let (sig, slot) = (info.signal.0, info.slot);
            // The driver has vector entries in this run (a record assigned whole, then one of its
            // fields): the commit applies `out` before `outv`, so the element joins the vector
            // entries, in order, as an entry of one element. No skip: the entries before it
            // decide what the signal holds.
            if self.has_entries(info, 2) {
                self.elem_after_outv(info, r.offset, code);
                return true;
            }
            // The signal and the driver have the code and nothing of this run is pending: the
            // commit would find no change (`Signal::commit_code`), so the entry is not made.
            let had = self.has_entries(info, 1);
            if !had
                && self.st.same_wanted(info.local)
                && self.st.same_seen(
                    info.local,
                    self.sh.signals[sig as usize].direct_same(slot, r.offset, code),
                )
            {
                self.note_skipped();
                return true;
            }
            if had && self.redrive_out(sig, slot, r.offset, code) {
                return true;
            }
            self.mark_entries(info, 1);
            self.st.act |= ACT_ASSIGNED;
            self.st.gate_off(info.local);
            self.st.out.push(Out {
                sig,
                slot,
                elem: r.offset,
                code: u32::from(code),
            });
            return true;
        }
        let s = &self.sh.signals[info.signal.0 as usize];
        if !matches!(s.ty.elem, crate::value::Elem::Logic) {
            return false;
        }
        let w = &mut self.st.waveforms[info.local as usize];
        // The signal's own code array is dense and hot: ask it first, the driver slot (one per
        // process, scattered in memory) only when the value would not change.
        if s.skip_ok && s.cur_code(r.offset as usize) == code && {
            let ds = &s.drivers[info.slot as usize];
            ds.value.code((r.offset - ds.range.offset) as usize) == code
                && (!ds.shared || s.sole(r))
        } {
            w.phantom.push(r);
            self.st.act |= ACT_ASSIGNED;
            self.st.phantom_of(info.local);
            return true;
        }
        let now = self.sh.now;
        w.quick = Some(Quick {
            time: now,
            elem: r.offset,
            code,
        });
        self.st.act |= ACT_ASSIGNED;
        self.st.schedule(now, d);
        true
    }

    /// `assign_code` of `code` to the one element `r` of driver `d` with zero delay (transport
    /// or inertial without rejection): true when the usual fast case took it, false (nothing
    /// done) where `assign_code` must run, which also produces every error.
    #[inline]
    pub fn assign_code_now(&mut self, d: DriverId, r: Range, code: u8) -> bool {
        (r.len == 1 && self.assign_direct_code(d, r.offset, code))
            || self.assign_code_fast(d, Some(r), Time::ZERO, code, DelayMode::Transport)
    }

    /// `assign_code_now` of one element for the usual case, an idle direct driver with no vector
    /// entry of this run, in one pass: the skip test, else one entry. False, nothing done, for
    /// anything else (`assign_code_fast` decides those).
    #[inline(always)]
    pub fn assign_direct_code(&mut self, d: DriverId, elem: u32, code: u8) -> bool {
        let Some(info) = self.sh.drivers.get(d.0 as usize) else {
            return false;
        };
        if !info.direct
            || info.owner != self.pid
            || code >= 9
            || elem.wrapping_sub(info.range.offset) >= info.range.len
        {
            return false;
        }
        self.direct_code_entry(info.signal.0, info.slot, info.local, elem, code)
    }

    /// `assign_direct_code` past the driver's facts (direct, this process's, `elem` in it):
    /// false, nothing done, when the driver is not idle or has vector entries of this run.
    #[inline(always)]
    fn direct_code_entry(&mut self, sig: u32, slot: u32, local: u32, elem: u32, code: u8) -> bool {
        if !self.st.calm(local as usize) || self.has_entries_of(sig, slot, local, 2) {
            return false;
        }
        let had = self.has_entries_of(sig, slot, local, 1);
        if !had
            && self.st.same_wanted(local)
            && self.st.same_seen(
                local,
                self.sh.signals[sig as usize].direct_same(slot, elem, code),
            )
        {
            self.note_skipped();
            return true;
        }
        if had && self.redrive_out(sig, slot, elem, code) {
            return true;
        }
        self.mark_entries_of(local, 1);
        self.st.act |= ACT_ASSIGNED;
        self.st.gate_off(local);
        self.st.out.push(Out {
            sig,
            slot,
            elem,
            code: u32::from(code),
        });
        true
    }

    /// `assign_code_now` where the assignment would change nothing (the driver and the signal
    /// have `code`, the signal allows skipping, nothing is pending): it is skipped as
    /// `assign_code_fast` skips it. False, nothing done, otherwise: `assign_code_now` must run.
    #[inline]
    pub fn skip_code_now(&mut self, d: DriverId, r: Range, code: u8) -> bool {
        let Some(info) = self.sh.drivers.get(d.0 as usize) else {
            return false;
        };
        if code >= 9 || info.owner != self.pid || r.len != 1 || !info.range.contains(r) {
            return false;
        }
        let w = &self.st.waveforms[info.local as usize];
        if !w.idle() || !w.phantom.is_empty() {
            let again = w.idle() && !info.direct;
            return again && self.skip_again(d, r, code_planes(code));
        }
        let s = &self.sh.signals[info.signal.0 as usize];
        if info.direct {
            let same = !self.has_entries(info, 1)
                && !self.has_entries(info, 2)
                && s.direct_same(info.slot, r.offset, code);
            if same {
                self.note_skipped();
            }
            return same;
        }
        let same = matches!(s.ty.elem, crate::value::Elem::Logic)
            && s.skip_ok
            && s.cur_code(r.offset as usize) == code
            && {
                let ds = &s.drivers[info.slot as usize];
                ds.value.code((r.offset - ds.range.offset) as usize) == code
                    && (!ds.shared || s.sole(r))
            };
        if same {
            self.st.waveforms[info.local as usize].phantom.push(r);
            self.st.act |= ACT_ASSIGNED;
            self.st.phantom_of(info.local);
        }
        same
    }

    /// A zero-delay assignment of `planes` (masked to `r`) to idle driver `d`, which is not direct
    /// and holds skipped assignments of the run (`Waveform::phantom`): skipped too when the fast
    /// paths' skip test holds (#720). False, nothing done, otherwise: the general path flushes the
    /// skipped ones first. The caller checked the driver's owner and that it covers `r` (at most
    /// 64 elements).
    #[inline(never)]
    fn skip_again(&mut self, d: DriverId, r: Range, planes: [u64; 4]) -> bool {
        let info = &self.sh.drivers[d.0 as usize];
        let s = &self.sh.signals[info.signal.0 as usize];
        let ds = &s.drivers[info.slot as usize];
        let (Buf::Planes { b: dv, .. }, Buf::Planes { b: cv, .. }) = (&ds.value, &s.cur) else {
            return false;
        };
        let n = r.len as usize;
        let planes = planes.map(|p| p & yavs_logic::wide::nmask(n));
        let rel = (r.offset - ds.range.offset) as usize;
        let same = s.skip_ok
            && yavs_logic::wide::get_block(dv, rel, n) == planes
            && yavs_logic::wide::get_block(cv, r.offset as usize, n) == planes
            && (!ds.shared || s.sole(r));
        if same {
            self.again_phantom(info.local, r);
        }
        same
    }

    /// `skip_again` of one element of a byte signal.
    #[inline(never)]
    fn skip_again_bytes(&mut self, d: DriverId, r: Range, bytes: &[u8]) -> bool {
        let sig = self.sh.drivers[d.0 as usize].signal.0 as usize;
        let same = self.unchanged(sig, d, r, ValueRef::Bytes(bytes));
        if same {
            self.again_phantom(self.sh.drivers[d.0 as usize].local, r);
        }
        same
    }

    /// One more skipped assignment of `r` on the driver `local`, which is in `phantoms` already;
    /// a repeat of the last range is not listed again (`flush_phantoms` would queue it twice).
    fn again_phantom(&mut self, local: u32, r: Range) {
        let w = &mut self.st.waveforms[local as usize];
        if w.phantom.last() != Some(&r) {
            w.phantom.push(r);
        }
        self.st.act |= ACT_ASSIGNED;
    }

    /// Driver `d` gets a waveform or a skipped general assignment: if it is direct, compiled code
    /// skips nothing of this process any more (`ProcState::gate_shut`).
    #[inline]
    fn shut_direct(&mut self, d: DriverId) {
        if self
            .sh
            .drivers
            .get(d.0 as usize)
            .is_some_and(|i| i.direct || i.bdirect)
        {
            self.st.shut_gate();
        }
    }

    /// The word compiled code tests for the skip of a drive (`ProcState::gate`) and clears when it
    /// keeps a drive for later.
    #[inline]
    pub fn gate_addr(&self) -> *const u64 {
        self.st.gate[0].as_ptr()
    }

    /// A bit of the plan gate (`ProcState::gate`) for the kernel drivers `ds` (each `drive_skip_ok`): set
    /// while `drive_clean` holds for them, since force, release, deposit and a waveform shut it
    /// and an entry takes it. 0: none to give.
    #[cold]
    pub fn plan_gate(&mut self, ds: &[DriverId]) -> u64 {
        let n = self.st.plans;
        if self.st.gate_shut || n >= 64 {
            return 0;
        }
        self.st.plans = n + 1;
        let bit = 1u64 << n;
        for d in ds {
            let local = self.sh.drivers[d.0 as usize].local as usize;
            self.st.gate_bits[local][1] |= bit;
        }
        self.st.gate_base[1] |= bit;
        // Entries of this run made already: only the next run may skip.
        if self.drive_clean(ds) {
            *self.st.gate[1].get_mut() |= bit;
        }
        bit
    }

    /// The signal driver `d` drives.
    pub fn driver_signal(&self, d: DriverId) -> SignalId {
        self.sh.drivers[d.0 as usize].signal
    }

    /// Whether `gate_set` is still to be asked for this process.
    #[inline(always)]
    pub fn gate_unset(&self) -> bool {
        !self.st.gate_set
    }

    /// Names the process's drivers for `ProcState::gate`: the `k`th of `ds` (below 64) is bit `k`.
    /// A run in progress keeps its gate closed if it has made entries already.
    #[cold]
    pub fn gate_init(&mut self, ds: impl Iterator<Item = DriverId>) {
        self.st.gate_set = true;
        if self.st.gate_shut {
            return;
        }
        let mut bits = vec![[0u64; 2]; self.st.waveforms.len()];
        let mut base = 0u64;
        for (k, d) in ds.enumerate().take(64) {
            let Some(i) = self
                .sh
                .drivers
                .get(d.0 as usize)
                .filter(|i| i.owner == self.pid)
            else {
                continue;
            };
            if (i.direct || i.bdirect) && self.sh.signals[i.signal.0 as usize].skip_ok {
                // Several of the machine's drivers can name one kernel driver (the fields of a
                // record pack): an entry through any closes them all.
                bits[i.local as usize][0] |= 1 << k;
                base |= 1 << k;
            }
        }
        self.st.gate_base = [base, 0];
        self.st.gate_bits = bits;
        // Entries of this run made before the code was entered: only the next run may skip.
        if self.st.out.is_empty() && self.st.outv.is_empty() && self.st.outb.is_empty() {
            *self.st.gate[0].get_mut() = base;
        } else {
            self.st.gate_taken = !0;
        }
    }

    /// Whether a zero-delay drive of `planes` (at most 64 elements) to `r` of direct driver `d`,
    /// bit `k` of compiled code's skip gate (`ProcState::gate`), changes nothing, asked when
    /// compiled code keeps no drive for later: the bit is in `gate_base` and no entry of the run
    /// took it (`gate_taken`; the word itself may be zeroed by drives compiled code kept and has
    /// handed over since), and the signal holds the value (`Signal::cur_holds`: under an open bit
    /// the driving value is the current one, as for compiled code's compare). The skip test of
    /// `assign_planes_fast` without its look-ups; `gate_skipped` then takes the skip.
    #[inline]
    pub fn gate_same(&self, k: u32, d: DriverId, r: Range, planes: [u64; 4]) -> bool {
        if k >= 64 || (self.st.gate_base[0] & !self.st.gate_taken) >> k & 1 == 0 {
            return false;
        }
        let Some(info) = self.sh.drivers.get(d.0 as usize) else {
            return false;
        };
        let n = r.len;
        (1..=64).contains(&n)
            && info.range.contains(r)
            && self.sh.signals[info.signal.0 as usize].cur_holds(r.offset, n, planes)
    }

    /// Compiled code handed over every drive it kept (`yavs_rt_drive_flush`): its skip gate word,
    /// which keeping zeroed, again as `gate_same` reads it.
    #[inline]
    pub fn gate_reopen(&mut self) {
        *self.st.gate[0].get_mut() = self.st.gate_base[0] & !self.st.gate_taken;
    }

    /// Assignments of this run were skipped without asking the kernel (`ProcState::gate` in compiled
    /// code, a record drive against its image): the same effect as the kernel's own skip, the run's
    /// delta stays.
    #[inline]
    pub fn gate_skipped(&mut self) {
        self.note_skipped();
    }

    /// Checks a skip made without asking the kernel against the full test of the direct paths: the driver is
    /// this process's, direct and covers the elements, its waveform is calm, it has no entry of
    /// this run, and the signal and the driving value hold the value. `Err` says what failed.
    pub fn gate_check(
        &self,
        d: DriverId,
        elem: u32,
        len: u32,
        block: [u64; 4],
    ) -> Result<(), String> {
        let info = self.sh.drivers.get(d.0 as usize).ok_or("no such driver")?;
        if info.owner != self.pid {
            return Err("driver of another process".into());
        }
        if !(info.direct || info.bdirect) {
            return Err("driver not direct".into());
        }
        if !info.range.contains(Range::new(elem, len)) {
            return Err(format!("{elem}+{len} outside the driver's range"));
        }
        let w = &self.st.waveforms[info.local as usize];
        if !w.idle() || !w.phantom.is_empty() {
            return Err("driver not calm".into());
        }
        if self.direct_entries(info) {
            return Err("driver has entries in this run".into());
        }
        let s = &self.sh.signals[info.signal.0 as usize];
        let same = match s.ty.elem {
            crate::value::Elem::Bytes(es) => {
                let b = block[0].to_le_bytes();
                len == 1
                    && es as usize <= 8
                    && s.direct_same_bytes(info.slot, elem, &b[..es as usize])
            }
            _ => {
                let p = block.map(|x| x & yavs_logic::wide::nmask(len as usize));
                s.direct_same_planes(info.slot, elem, len, p)
            }
        };
        if same {
            Ok(())
        } else {
            Err("the signal or the driving value does not hold the value".into())
        }
    }

    /// An assignment to a direct driver was skipped: the run's delta stays (the kernel's
    /// `empty_delta`), the driver's waveform does not change, so later assignments of the run
    /// still take the fast path (a skipped assignment of a direct driver leaves nothing to
    /// preempt: the entries of the run are the last assignment that wins).
    #[inline(always)]
    fn note_skipped(&mut self) {
        if self.st.phantoms.last() != Some(&SKIPPED) {
            self.first_skipped();
        }
    }

    #[cold]
    #[inline(never)]
    fn first_skipped(&mut self) {
        self.st.act |= ACT_ASSIGNED;
        self.st.phantoms.push(SKIPPED);
    }

    /// `assign_code_now` for `n` elements (`RUN_MIN` or more that cover a run of at most 64
    /// elements are one vector entry), `run(k)` being the offset in the signal and the code of
    /// the `k`th, in order, with the driver and its waveform looked up once: how many of them,
    /// from the front, the usual fast case took (the caller runs `assign_code` for the next one).
    /// A driver that is not direct takes one element at most: the first leaves a quick transaction.
    pub fn assign_codes_now(
        &mut self,
        d: DriverId,
        n: usize,
        run: impl Fn(usize) -> (u32, u8),
    ) -> usize {
        if n == 0 {
            return 0;
        }
        let Some(info) = self.sh.drivers.get(d.0 as usize) else {
            return 0;
        };
        if !info.direct {
            let (elem, code) = run(0);
            return usize::from(self.assign_code_now(d, Range::new(elem, 1), code));
        }
        let w = &self.st.waveforms[info.local as usize];
        if info.owner != self.pid || !w.idle() || !w.phantom.is_empty() {
            return 0;
        }
        let (sig, slot, range) = (info.signal.0, info.slot, info.range);
        // After a vector entry of the run each element joins the vector entries, as one at a time
        // through `assign_code_fast` would.
        if self.has_entries(info, 2) {
            // The batch as one run (a loop driving one element) folded into the last entry.
            if let Some((r, planes)) = codes_run(n, range, &run)
                && self.redrive_outv(sig, slot, r.offset, r.len, planes)
            {
                return n;
            }
            let mut taken = 0;
            while taken < n {
                let (elem, code) = run(taken);
                if code >= 9 || !range.contains(Range::new(elem, 1)) {
                    break;
                }
                self.elem_after_outv(info, elem, code);
                taken += 1;
            }
            return taken;
        }
        // A loop over a run of elements (a shift register): one vector entry.
        if n >= RUN_MIN
            && let Some((r, planes)) = codes_run(n, range, &run)
            && self.assign_planes_fast(d, Some(r), Time::ZERO, planes, None, DelayMode::Transport)
        {
            return n;
        }
        // As `assign_code_fast`: an element the signal and the driver hold already makes no entry
        // while nothing of this run is pending for it (no entry of the driver before this call,
        // none for the element in it; the batch holds at most `DRIVE_BATCH` elements).
        let fresh = !self.has_entries(info, 1);
        let first = self.st.out.len();
        let mut taken = 0;
        while taken < n {
            let (elem, code) = run(taken);
            if code >= 9 || !range.contains(Range::new(elem, 1)) {
                break;
            }
            taken += 1;
            if fresh
                && self.st.same_wanted(info.local)
                && self.st.same_seen(
                    info.local,
                    self.sh.signals[sig as usize].direct_same(slot, elem, code),
                )
                && !self.st.out[first..].iter().any(|o| o.elem == elem)
            {
                self.note_skipped();
                continue;
            }
            if (!fresh || self.st.out.len() > first) && self.redrive_out(sig, slot, elem, code) {
                continue;
            }
            self.st.act |= ACT_ASSIGNED;
            self.st.gate_off(info.local);
            self.st.out.push(Out {
                sig,
                slot,
                elem,
                code: u32::from(code),
            });
        }
        if self.st.out.len() > first {
            self.mark_entries(info, 1);
        }
        taken
    }

    /// The facts of direct driver `d` of this process, for `assign_ref_bytes` (a byte driver)
    /// or `assign_ref_code` and `assign_ref_planes` (a logic one); `None` for any other driver.
    pub fn direct_ref(&self, d: DriverId) -> Option<DirectRef> {
        let info = self.sh.drivers.get(d.0 as usize)?;
        ((info.bdirect || info.direct) && info.owner == self.pid).then_some(DirectRef {
            pid: self.pid,
            sig: info.signal.0,
            slot: info.slot,
            local: info.local,
            off: info.range.offset,
            len: info.range.len,
            logic: info.direct,
        })
    }

    /// `assign_direct_code` of one element `elem` through the logic driver of `r`
    /// (`direct_ref`): the same test and entry, the driver's facts not looked up. False, nothing
    /// done, where `assign_code_now` must run.
    #[inline(always)]
    pub fn assign_ref_code(&mut self, r: &DirectRef, elem: u32, code: u8) -> bool {
        r.logic
            && r.pid == self.pid
            && code < 9
            && elem.wrapping_sub(r.off) < r.len
            && self.direct_code_entry(r.sig, r.slot, r.local, elem, code)
    }

    /// `assign_planes_now` of `len` (1 to 64) elements from `elem` through the logic driver of
    /// `r` (`direct_ref`), as its direct case: the same test and entries, the driver's facts not
    /// looked up. False, nothing done, where `assign_planes_now` must run.
    #[inline(always)]
    pub fn assign_ref_planes(
        &mut self,
        r: &DirectRef,
        elem: u32,
        len: u32,
        planes: [u64; 4],
    ) -> bool {
        if !r.logic
            || r.pid != self.pid
            || len == 0
            || len > 64
            || elem < r.off
            || u64::from(elem) + u64::from(len) > u64::from(r.off) + u64::from(r.len)
            || !self.st.calm(r.local as usize)
        {
            return false;
        }
        self.direct_planes_entry(r.sig, r.slot, r.local, elem, len, planes);
        true
    }

    /// `assign_bytes_now` of one element `elem` through the driver of `r` (`direct_ref`) in one
    /// pass: the skip test, else one `OutB` entry. False, nothing done, where
    /// `assign_bytes_now` must run.
    #[inline(always)]
    pub fn assign_ref_bytes(&mut self, r: &DirectRef, elem: u32, bytes: &[u8]) -> bool {
        let n = bytes.len();
        if r.logic
            || r.pid != self.pid
            || n == 0
            || n > 8
            || elem.wrapping_sub(r.off) >= r.len
            || !self.st.calm(r.local as usize)
        {
            return false;
        }
        let s = &self.sh.signals[r.sig as usize];
        if !matches!(s.ty.elem, crate::value::Elem::Bytes(es) if es as usize == n) {
            return false;
        }
        let key = (r.sig, r.slot);
        let fresh = match &self.st.marks {
            Some(m) => m.d.get(r.local as usize) != Some(&(m.epoch << 2 | 3)),
            None => !self.st.outb.iter().any(|o| (o.sig, o.slot) == key),
        };
        if fresh
            && self.st.same_wanted(r.local)
            && self
                .st
                .same_seen(r.local, s.direct_same_bytes(r.slot, elem, bytes))
        {
            self.note_skipped();
            return true;
        }
        if !fresh && self.redrive_outb(r.sig, r.slot, elem, bytes) {
            return true;
        }
        if let Some(m) = &mut self.st.marks
            && let Some(x) = m.d.get_mut(r.local as usize)
        {
            *x = m.epoch << 2 | 3;
        }
        self.st.act |= ACT_ASSIGNED;
        self.st.gate_off(r.local);
        self.st.outb.push(OutB {
            sig: r.sig,
            slot: r.slot,
            elem,
            es: n as u32,
            val: pack8(bytes),
        });
        true
    }

    /// One zero-delay element of direct byte driver `info` with nothing pending: skipped when the
    /// signal and the driver hold `bytes` and nothing of this run is pending (the commit would
    /// find no change, `Signal::commit_bytes`), else an `OutB` entry. A later assignment of the
    /// run to the element takes over its entry (`redrive_outb`), else it is another entry.
    #[inline(always)]
    fn direct_bytes_entry(&mut self, info: &DriverInfo, elem: u32, bytes: &[u8]) {
        let sig = info.signal.0;
        let had = self.has_entries(info, 3);
        if !had
            && self.st.same_wanted(info.local)
            && self.st.same_seen(
                info.local,
                self.sh.signals[sig as usize].direct_same_bytes(info.slot, elem, bytes),
            )
        {
            self.note_skipped();
            return;
        }
        if had && self.redrive_outb(sig, info.slot, elem, bytes) {
            return;
        }
        self.mark_entries(info, 3);
        self.st.act |= ACT_ASSIGNED;
        self.st.gate_off(info.local);
        self.st.outb.push(OutB {
            sig,
            slot: info.slot,
            elem,
            es: bytes.len() as u32,
            val: pack8(bytes),
        });
    }

    /// `assign_bytes_now` of one element for the usual case, an idle direct byte driver, in one
    /// pass. False, nothing done, for anything else (`assign_bytes_fast` decides those).
    #[inline(always)]
    pub fn assign_direct_bytes(&mut self, d: DriverId, elem: u32, bytes: &[u8]) -> bool {
        let n = bytes.len();
        let Some(info) = self.sh.drivers.get(d.0 as usize) else {
            return false;
        };
        if !info.bdirect
            || info.owner != self.pid
            || n == 0
            || n > 8
            || elem.wrapping_sub(info.range.offset) >= info.range.len
            || !self.st.calm(info.local as usize)
            || !matches!(self.sh.signals[info.signal.0 as usize].ty.elem, crate::value::Elem::Bytes(es) if es as usize == n)
        {
            return false;
        }
        self.direct_bytes_entry(info, elem, bytes);
        true
    }

    /// `assign_bytes` of one element with zero delay (transport or inertial without rejection):
    /// true when the usual fast case took it, false (nothing done) where `assign_bytes` must
    /// run, which also produces every error.
    #[inline]
    pub fn assign_bytes_now(&mut self, d: DriverId, r: Range, bytes: &[u8]) -> bool {
        self.assign_bytes_fast(d, Some(r), Time::ZERO, bytes, DelayMode::Transport)
    }

    /// `assign_blocks` of at most 64 elements given as their four planes to `r` (the whole driver
    /// when `None`) of driver `d` with
    /// zero delay (transport or inertial without rejection): true when the usual fast case took
    /// it, false (nothing done) where `assign_blocks` must run, which also produces every error.
    #[inline]
    pub fn assign_planes_now(&mut self, d: DriverId, r: Option<Range>, planes: [u64; 4]) -> bool {
        self.assign_planes_fast(d, r, Time::ZERO, planes, None, DelayMode::Transport)
    }

    /// `assign_planes_now` of the whole of direct driver `d` (at most 64 elements) for a caller
    /// that assigns each of its drivers at most once per run and only with a value other than
    /// the one it drove last (cycle mode's export): no skip test and no search for earlier
    /// entries of the driver. False, nothing done, where `assign_planes_now` must run.
    #[inline]
    pub fn publish_planes(&mut self, d: DriverId, planes: [u64; 4]) -> bool {
        let Some(info) = self.sh.drivers.get(d.0 as usize) else {
            return false;
        };
        let len = info.range.len;
        if !info.direct
            || info.owner != self.pid
            || len == 0
            || len > 64
            || !self.st.calm(info.local as usize)
        {
            return false;
        }
        debug_assert!(
            !self.has_entries(info, 1) && !self.has_entries(info, 2),
            "publish_planes: a second assignment of a driver in one run"
        );
        let m = yavs_logic::wide::nmask(len as usize);
        self.mark_entries(info, 2);
        self.st.act |= ACT_ASSIGNED;
        self.st.gate_off(info.local);
        self.st.outv.push(OutV {
            sig: info.signal.0,
            slot: info.slot,
            elem: info.range.offset,
            len,
            planes: planes.map(|p| p & m),
        });
        true
    }

    /// `assign_planes_now` of more than 64 elements, the plane blocks as `assign_blocks` takes
    /// them: the fast case only, false (nothing done) where `assign_blocks` must run.
    #[inline]
    pub fn assign_wide_now(&mut self, d: DriverId, r: Option<Range>, blocks: &[u8]) -> bool {
        self.assign_wide_fast(d, r, Time::ZERO, blocks, DelayMode::Transport)
    }

    /// `assign` of a logic value of at most 64 elements given as the plane blocks `read_into`
    /// produces for it: four little-endian `u64` planes (`blocks` is exactly 32 bytes for up to
    /// 64 elements, 32 per 64 more), unused bits zero. No `LogicVec` or `Value` is needed.
    #[inline]
    pub fn assign_blocks(
        &mut self,
        d: DriverId,
        target: Option<Range>,
        delay: Time,
        blocks: &[u8],
        mode: DelayMode,
    ) -> Result<(), SimError> {
        // One word of 64 elements or less: the usual vector.
        if let [b] = blocks.as_chunks::<32>().0
            && blocks.len() == 32
            && self.assign_planes_fast(d, target, delay, words(b), None, mode)
        {
            return Ok(());
        }
        self.assign_blocks_slow(d, target, delay, blocks, mode)
    }

    #[inline(never)]
    fn assign_blocks_slow(
        &mut self,
        d: DriverId,
        target: Option<Range>,
        delay: Time,
        blocks: &[u8],
        mode: DelayMode,
    ) -> Result<(), SimError> {
        if blocks.len() > 32 && self.assign_wide_fast(d, target, delay, blocks, mode) {
            return Ok(());
        }
        let (_, r) = self.target(d, target)?;
        let n = r.len as usize;
        if blocks.len() != n.div_ceil(64) * 32 {
            return Err(self.error(ErrorKind::InvalidAssign(format!(
                "{} plane bytes for {n} elements",
                blocks.len()
            ))));
        }
        let blocks: Vec<[u64; 4]> = blocks.as_chunks::<32>().0.iter().map(words).collect();
        let v = LogicVec::from_repr(yavs_logic::Planes::from_blocks(n, blocks));
        self.assign(d, target, &[(delay, &v)], mode)
    }

    /// `assign` of one element of a byte signal (an enum, an integer, a boolean, a real: at
    /// most 8 bytes) with one waveform element, given as its bytes: the usual scalar assignment
    /// without building a value or a waveform list.
    #[inline]
    pub fn assign_bytes(
        &mut self,
        d: DriverId,
        target: Option<Range>,
        delay: Time,
        bytes: &[u8],
        mode: DelayMode,
    ) -> Result<(), SimError> {
        if self.assign_bytes_fast(d, target, delay, bytes, mode) {
            return Ok(());
        }
        self.assign_bytes_slow(d, target, delay, bytes, mode)
    }

    #[inline(never)]
    fn assign_bytes_slow(
        &mut self,
        d: DriverId,
        target: Option<Range>,
        delay: Time,
        bytes: &[u8],
        mode: DelayMode,
    ) -> Result<(), SimError> {
        self.assign(d, target, &[(delay, bytes)], mode)
    }

    /// The common scalar byte case of `assign` in one pass: one element to a driver with nothing
    /// pending is kept as a `BQuick` (an unchanged zero-delay one is skipped as in `assign`).
    /// False when the general path must run (it also produces every error).
    #[inline(always)]
    fn assign_bytes_fast(
        &mut self,
        d: DriverId,
        target: Option<Range>,
        delay: Time,
        bytes: &[u8],
        mode: DelayMode,
    ) -> bool {
        let Some(info) = self.sh.drivers.get(d.0 as usize) else {
            return false;
        };
        let r = target.unwrap_or(info.range);
        let at = self.fast_time(delay, mode);
        let n = bytes.len();
        if at.is_none()
            || info.owner != self.pid
            || r.len != 1
            || n == 0
            || n > 8
            || !info.range.contains(r)
        {
            return false;
        }
        let sig = info.signal.0 as usize;
        if !matches!(self.sh.signals[sig].ty.elem, crate::value::Elem::Bytes(es) if es as usize == n)
        {
            return false;
        }
        let local = info.local as usize;
        if !self.st.calm(local) {
            let w = &self.st.waveforms[local];
            let again = w.idle() && !info.bdirect && at == Some(self.sh.now);
            return again && self.skip_again_bytes(d, r, bytes);
        }
        let now = self.sh.now;
        let at = at.unwrap_or(now);
        if info.bdirect {
            if at == now {
                self.direct_bytes_entry(info, r.offset, bytes);
                return true;
            }
            // The entries commit at the end of the run, before this one: the general path
            // orders them (inertial preemption must see them).
            if self.direct_entries(info) {
                return false;
            }
            self.st.shut_gate();
        }
        if at == now && self.unchanged(sig, d, r, ValueRef::Bytes(bytes)) {
            let w = &mut self.st.waveforms[local];
            w.phantom.push(r);
            self.st.act |= ACT_ASSIGNED;
            self.st.phantom_of(local as u32);
            return true;
        }
        let val = pack8(bytes);
        self.st.waveforms[local].bquick = Some(BQuick {
            time: at,
            elem: r.offset,
            es: n as u8,
            val,
        });
        self.st.act |= ACT_ASSIGNED;
        self.st.schedule(at, d);
        true
    }

    /// The common vector case of `assign` in one pass: a zero-delay assignment of at most 64
    /// logic elements (`planes`, `len` elements) to a driver with nothing pending is kept as a
    /// `VQuick`, no list entry and no value buffer. False when the general path must run (it
    /// also produces every error).
    #[inline(always)]
    fn assign_planes_fast(
        &mut self,
        d: DriverId,
        target: Option<Range>,
        delay: Time,
        planes: [u64; 4],
        want: Option<u32>,
        mode: DelayMode,
    ) -> bool {
        let Some(info) = self.sh.drivers.get(d.0 as usize) else {
            return false;
        };
        let r = target.unwrap_or(info.range);
        let at = self.fast_time(delay, mode);
        let len = r.len;
        if at.is_none()
            || info.owner != self.pid
            || want.is_some_and(|w| w != len)
            || len == 0
            || len > 64
            || !info.range.contains(r)
        {
            return false;
        }
        if !self.st.calm(info.local as usize) {
            let w = &self.st.waveforms[info.local as usize];
            let again = w.idle() && !info.direct && at == Some(self.sh.now);
            return again && self.skip_again(d, r, planes);
        }
        let now = self.sh.now;
        let at = at.unwrap_or(now);
        if at > now {
            if (info.direct && self.direct_entries(info))
                || !matches!(
                    self.sh.signals[info.signal.0 as usize].ty.elem,
                    crate::value::Elem::Logic
                )
            {
                return false;
            }
            if info.direct {
                self.st.shut_gate();
            }
            let planes = planes.map(|p| p & yavs_logic::wide::nmask(len as usize));
            self.st.waveforms[info.local as usize].vquick = Some(VQuick {
                time: at,
                elem: r.offset,
                len,
                planes,
            });
            self.st.act |= ACT_ASSIGNED;
            self.st.schedule(at, d);
            return true;
        }
        if info.direct {
            self.direct_planes_entry(info.signal.0, info.slot, info.local, r.offset, len, planes);
            return true;
        }
        let s = &self.sh.signals[info.signal.0 as usize];
        let ds = &s.drivers[info.slot as usize];
        let (Buf::Planes { b: dv, .. }, Buf::Planes { b: cv, .. }) = (&ds.value, &s.cur) else {
            return false;
        };
        let w = &mut self.st.waveforms[info.local as usize];
        let planes = planes.map(|p| p & yavs_logic::wide::nmask(len as usize));
        let rel = (r.offset - ds.range.offset) as usize;
        let n = len as usize;
        if s.skip_ok
            && yavs_logic::wide::get_block(dv, rel, n) == planes
            && yavs_logic::wide::get_block(cv, r.offset as usize, n) == planes
            && (!ds.shared || s.sole(r))
        {
            w.phantom.push(r);
            self.st.act |= ACT_ASSIGNED;
            self.st.phantom_of(info.local);
            return true;
        }
        let now = self.sh.now;
        w.vquick = Some(VQuick {
            time: now,
            elem: r.offset,
            len,
            planes,
        });
        self.st.act |= ACT_ASSIGNED;
        self.st.schedule(now, d);
        true
    }

    /// A zero-delay assignment of more than 64 logic elements (`blocks`, as in `assign_blocks`) to
    /// a direct driver with nothing pending: one `OutV` entry per plane word, committed at the end
    /// of the run like those of a short vector (a wide register or bus). False (nothing done)
    /// where the general path must run (it also produces every error).
    #[inline(never)]
    fn assign_wide_fast(
        &mut self,
        d: DriverId,
        target: Option<Range>,
        delay: Time,
        blocks: &[u8],
        mode: DelayMode,
    ) -> bool {
        let Some(info) = self.sh.drivers.get(d.0 as usize) else {
            return false;
        };
        let r = target.unwrap_or(info.range);
        let n = r.len as usize;
        if !info.direct
            || info.owner != self.pid
            || n <= 64
            || blocks.len() != n.div_ceil(64) * 32
            || !info.range.contains(r)
            || self.fast_time(delay, mode) != Some(self.sh.now)
        {
            return false;
        }
        let w = &self.st.waveforms[info.local as usize];
        if !w.idle() || !w.phantom.is_empty() {
            return false;
        }
        self.mark_entries(info, 2);
        self.st.gate_off(info.local);
        let (sig, slot) = (info.signal.0, info.slot);
        for (i, b) in blocks.as_chunks::<32>().0.iter().enumerate() {
            let len = (n - 64 * i).min(64);
            self.st.act |= ACT_ASSIGNED;
            self.st.outv.push(OutV {
                sig,
                slot,
                elem: r.offset + 64 * i as u32,
                len: len as u32,
                planes: words(b).map(|p| p & yavs_logic::wide::nmask(len)),
            });
        }
        true
    }

    /// The time a fast-path assignment takes effect: `now` for a zero delay (transport, or
    /// inertial without rejection), a later time for a positive delay with the same modes;
    /// `None` where the general path must run (it also produces every error).
    #[inline(always)]
    fn fast_time(&self, delay: Time, mode: DelayMode) -> Option<Time> {
        match mode {
            DelayMode::Inertial { reject: Some(t) } if t != Time::ZERO => return None,
            _ => {}
        }
        if delay == Time::ZERO {
            return Some(self.sh.now);
        }
        self.after(delay).ok().filter(|&t| t > self.sh.now)
    }

    /// A transaction of one logic element of the process's own idle driver at `at`, later than
    /// now, when the run has no direct entry yet: a quick transaction, as `assign_code_fast`
    /// makes it. False (nothing done) otherwise; the caller then uses `assign_code`.
    #[inline]
    fn assign_later(&mut self, d: DriverId, elem: u32, at: Time, code: u8) -> bool {
        let Some(info) = self.sh.drivers.get(d.0 as usize) else {
            return false;
        };
        if info.owner != self.pid
            || code >= 9
            || !self.st.out.is_empty()
            || !self.st.outv.is_empty()
            || !self.st.outb.is_empty()
            || !info.range.contains(Range::new(elem, 1))
            || !matches!(
                self.sh.signals[info.signal.0 as usize].ty.elem,
                crate::value::Elem::Logic
            )
        {
            return false;
        }
        let w = &mut self.st.waveforms[info.local as usize];
        if !w.idle() || !w.phantom.is_empty() {
            return false;
        }
        w.quick = Some(Quick {
            time: at,
            elem,
            code,
        });
        self.st.act |= ACT_ASSIGNED;
        self.st.schedule(at, d);
        true
    }

    /// One element of direct driver `info` that has vector entries in this run (a record assigned
    /// whole, then one of its fields): the commit applies `out` before `outv`, so the element
    /// joins the vector entries, in order, as an entry of one element (in the last one when that
    /// is the driver's and covers it or is next to it). No skip: the entries before it decide
    /// what the signal holds.
    #[inline(always)]
    fn elem_after_outv(&mut self, info: &DriverInfo, elem: u32, code: u8) {
        let (sig, slot, planes) = (info.signal.0, info.slot, code_planes(code));
        if !self.redrive_outv(sig, slot, elem, 1, planes)
            && !self.extend_outv(sig, slot, elem, 1, planes)
        {
            self.st.act |= ACT_ASSIGNED;
            self.st.gate_off(info.local);
            self.st.outv.push(OutV {
                sig,
                slot,
                elem,
                len: 1,
                planes,
            });
        }
    }

    /// A zero-delay drive of element `elem` of driver `slot` of `sig`, which has `out` entries in
    /// this run: when the driver's latest entry, among the run's last `REDRIVE_SCAN`, is of that
    /// element, it takes the new code and no entry is added (LRM 10.5.2.2: the later transaction
    /// deletes the earlier one at the same time). Nothing of the driver comes after that entry.
    /// False, nothing done, otherwise (another element: a loop over a vector's elements stops at
    /// once).
    #[inline(always)]
    fn redrive_out(&mut self, sig: u32, slot: u32, elem: u32, code: u8) -> bool {
        let n = self.st.out.len();
        // ponytail: a fixed window over other drivers' entries; a per-driver index of its last
        // entry if longer runs of them between two drives of one element show up.
        for o in self.st.out[n.saturating_sub(REDRIVE_SCAN)..]
            .iter_mut()
            .rev()
        {
            if o.slot == slot && o.sig == sig {
                if o.elem != elem {
                    return false;
                }
                o.code = u32::from(code);
                return true;
            }
        }
        false
    }

    /// `redrive_out` for the `outb` entry of one element of a byte driver.
    #[inline(always)]
    fn redrive_outb(&mut self, sig: u32, slot: u32, elem: u32, bytes: &[u8]) -> bool {
        let n = self.st.outb.len();
        for o in self.st.outb[n.saturating_sub(REDRIVE_SCAN)..]
            .iter_mut()
            .rev()
        {
            if o.slot == slot && o.sig == sig {
                if o.elem != elem || o.es as usize != bytes.len() {
                    return false;
                }
                o.val = pack8(bytes);
                return true;
            }
        }
        false
    }

    /// The run's last vector entry, when it is of driver `slot` of `sig`, and `len` elements from
    /// `elem` (planes masked to `len`) lie within it or cover it: the later drive takes those
    /// elements in it, as `codes_run` does within one entry. It is the driver's latest entry (its
    /// `out` entries come first at commit), so nothing of the driver after it sees the change.
    #[inline(always)]
    fn redrive_outv(&mut self, sig: u32, slot: u32, elem: u32, len: u32, planes: [u64; 4]) -> bool {
        let Some(o) = self.st.outv.last_mut() else {
            return false;
        };
        if o.sig != sig || o.slot != slot {
            return false;
        }
        if elem >= o.elem && elem + len <= o.elem + o.len {
            let sh = elem - o.elem;
            let m = yavs_logic::wide::nmask(len as usize) << sh;
            for (p, q) in o.planes.iter_mut().zip(planes) {
                *p = *p & !m | q << sh;
            }
            return true;
        }
        if elem <= o.elem && elem + len >= o.elem + o.len {
            (o.elem, o.len, o.planes) = (elem, len, planes);
            return true;
        }
        false
    }

    /// The run's last vector entry, when it is of driver `slot` of `sig` and `len` elements from
    /// `elem` (planes masked to `len`) continue it up or down within 64 elements, takes them: a
    /// loop over the parts of a vector (`v(i) <= x` of bytes) is one entry, one commit. Nothing
    /// of the driver can follow that entry, so the order of its entries is kept.
    #[inline(always)]
    fn extend_outv(&mut self, sig: u32, slot: u32, elem: u32, len: u32, planes: [u64; 4]) -> bool {
        let Some(o) = self.st.outv.last_mut() else {
            return false;
        };
        if o.sig != sig || o.slot != slot || o.len + len > 64 {
            return false;
        }
        if o.elem + o.len == elem {
            for (p, q) in o.planes.iter_mut().zip(planes) {
                *p |= q << o.len;
            }
        } else if elem + len == o.elem {
            for (p, q) in o.planes.iter_mut().zip(planes) {
                *p = *p << len | q;
            }
            o.elem = elem;
        } else {
            return false;
        }
        o.len += len;
        true
    }

    /// The process has a direct entry for `slot` of signal `sig` in this run (they commit at its
    /// end, so a delayed assignment must come after them: the general path orders it).
    #[inline(always)]
    fn direct_entries(&self, info: &DriverInfo) -> bool {
        let Some(m) = &self.st.marks else {
            let key = (info.signal.0, info.slot);
            return self.st.out.iter().any(|o| (o.sig, o.slot) == key)
                || self.st.outv.iter().any(|o| (o.sig, o.slot) == key)
                || self.st.outb.iter().any(|o| (o.sig, o.slot) == key);
        };
        m.d.get(info.local as usize)
            .is_some_and(|&x| x >> 2 == m.epoch && x & 3 != 0)
    }

    /// The zero-delay vector entry of `len` (1 to 64) elements from `elem` of the idle direct
    /// driver in `slot` of `sig` (`local` in this process), as `assign_planes_fast` makes it.
    #[inline(always)]
    fn direct_planes_entry(
        &mut self,
        sig: u32,
        slot: u32,
        local: u32,
        elem: u32,
        len: u32,
        planes: [u64; 4],
    ) {
        let planes = planes.map(|p| p & yavs_logic::wide::nmask(len as usize));
        // One-element entries of the driver (the fields of a record before this one) are
        // applied before the vector entries, which is the order they were made in.
        // Nothing of this run on the driver and the signal and its driving value have the
        // value: the commit would only set the elements pending (`direct_same_planes`).
        let vec = self.has_entries_of(sig, slot, local, 2);
        if !vec
            && !self.has_entries_of(sig, slot, local, 1)
            && self.st.same_wanted(local)
            && self.st.same_seen(
                local,
                self.sh.signals[sig as usize].direct_same_planes(slot, elem, len, planes),
            )
        {
            self.note_skipped();
            return;
        }
        if vec
            && (self.redrive_outv(sig, slot, elem, len, planes)
                || self.extend_outv(sig, slot, elem, len, planes))
        {
            return;
        }
        self.mark_entries_of(local, 2);
        self.st.act |= ACT_ASSIGNED;
        self.st.gate_off(local);
        self.st.outv.push(OutV {
            sig,
            slot,
            elem,
            len,
            planes,
        });
    }

    /// Driver `local` has `kind` (1 `out`, 2 `outv`, 3 `outb`) entries in this run.
    #[inline(always)]
    fn has_entries(&self, info: &DriverInfo, kind: u64) -> bool {
        self.has_entries_of(info.signal.0, info.slot, info.local, kind)
    }

    /// `has_entries` of the driver in `slot` of `sig`, `local` in this process.
    #[inline(always)]
    fn has_entries_of(&self, sig: u32, slot: u32, local: u32, kind: u64) -> bool {
        let Some(m) = &self.st.marks else {
            let key = (sig, slot);
            return match kind {
                1 => self.st.out.iter().any(|o| (o.sig, o.slot) == key),
                2 => self.st.outv.iter().any(|o| (o.sig, o.slot) == key),
                _ => self.st.outb.iter().any(|o| (o.sig, o.slot) == key),
            };
        };
        m.d.get(local as usize) == Some(&(m.epoch << 2 | kind))
    }

    /// Driver `local` has `kind` entries now.
    #[inline(always)]
    fn mark_entries(&mut self, info: &DriverInfo, kind: u64) {
        self.mark_entries_of(info.local, kind);
    }

    /// `mark_entries` of driver `local`.
    #[inline(always)]
    fn mark_entries_of(&mut self, local: u32, kind: u64) {
        if let Some(m) = &mut self.st.marks {
            let v = m.epoch << 2 | kind;
            if let Some(x) = m.d.get_mut(local as usize) {
                *x = v;
            }
        }
    }

    /// Whether a zero-delay assignment of `v` to `r` of driver `d` would change nothing: the
    /// signal allows skipping (`Config::skip_unchanged`), `d` has nothing pending, `r` has no
    /// other source, and the driver and the signal already hold `v`.
    fn unchanged(&self, sig: usize, d: DriverId, r: Range, v: ValueRef<'_>) -> bool {
        let s = &self.sh.signals[sig];
        let Ok(info) = self.own(d) else {
            return false;
        };
        if !s.skip_ok || !self.st.waveforms[info.local as usize].idle() || r.len == 0 {
            return false;
        }
        let ds = &s.drivers[info.slot as usize];
        // The value of a lagging driver is in the driving value (`Signal::lag`).
        if s.lag && !ds.shared {
            return false;
        }
        let (rel, n) = ((r.offset - ds.range.offset) as usize, r.len as usize);
        // The cheap tests first: most assignments of a running design change something.
        ds.value.same_as(rel, n, v)
            && s.cur.same_as(r.offset as usize, n, v)
            && (!ds.shared || s.sole(r))
    }

    /// Drops what the run's lists hold twice (#761): of direct entries of one element (or range)
    /// the last one, as the commit would leave it, and repeated scheduled times and skipped
    /// assignments. A process that never suspends lists one entry per assignment for the whole
    /// of its activation, so its caller trims now and then.
    pub fn trim_run(&mut self) {
        keep_last(&mut self.st.out, |o| (o.sig, o.slot, o.elem, 0));
        keep_last(&mut self.st.outv, |o| (o.sig, o.slot, o.elem, o.len));
        keep_last(&mut self.st.outb, |o| (o.sig, o.slot, o.elem, 0));
        keep_last(&mut self.st.scheduled, |&(t, d)| (t, d));
        keep_last(&mut self.st.phantoms, |&l| l);
        for w in &mut self.st.waveforms {
            if w.phantom.len() > 1 {
                keep_last(&mut w.phantom, |&r| r);
            }
        }
    }

    /// The skipped assignments of driver `d` this run become real transactions again, before
    /// a later assignment of the run preempts them as it would have.
    fn flush_phantoms(&mut self, d: DriverId) -> Result<(), SimError> {
        let info = self.own(d)?;
        let (local, sig, slot) = (
            info.local as usize,
            info.signal.0 as usize,
            info.slot as usize,
        );
        let ps = std::mem::take(&mut self.st.waveforms[local].phantom);
        let ds = &self.sh.signals[sig].drivers[slot];
        for r in ps {
            let rel = (r.offset - ds.range.offset) as usize;
            let value = Some(ds.value.extract(rel, r.len as usize));
            let time = self.sh.now;
            let mut t = TxnList::new();
            t.push(Txn {
                time,
                range: r,
                value,
            });
            self.st.waved = true;
            self.shut_direct(d);
            self.st.waveforms[local].schedule(r, Some(time), &mut t);
            self.st.act |= ACT_ASSIGNED;
            self.st.schedule(time, d);
        }
        Ok(())
    }

    /// `d <= value;` on the whole driver (zero-delay inertial).
    pub fn drive<'v>(
        &mut self,
        d: DriverId,
        value: impl Into<ValueRef<'v>>,
    ) -> Result<(), SimError> {
        let v = value.into();
        self.assign(d, None, &[(Time::ZERO, v)], DelayMode::INERTIAL)
    }

    /// A null transaction (`s <= null after T`) on a guarded signal's driver: the elements
    /// disconnect after `after`, or after the signal's disconnection time when `None`.
    pub fn disconnect(
        &mut self,
        d: DriverId,
        target: Option<Range>,
        after: Option<Time>,
        mode: DelayMode,
    ) -> Result<(), SimError> {
        self.spill_out(d);
        let (sig, r) = self.target(d, target)?;
        let s = &self.sh.signals[sig];
        if s.guard.is_none() {
            return Err(self.error(ErrorKind::InvalidAssign(format!(
                "null transaction on unguarded signal {}",
                s.name
            ))));
        }
        let delay = after.unwrap_or(s.disconnect);
        let mut new = TxnList::new();
        self.push_txn(&mut new, r, delay, None)?;
        self.schedule(d, r, &mut new, mode)
    }

    fn target(&self, d: DriverId, target: Option<Range>) -> Result<(usize, Range), SimError> {
        let info = self.own(d)?;
        let r = target.unwrap_or(info.range);
        if r.offset.checked_add(r.len).is_none() || !info.range.contains(r) {
            return Err(self.error(ErrorKind::InvalidAssign("target outside the driver".into())));
        }
        Ok((info.signal.0 as usize, r))
    }

    /// Append one waveform element, checking ascending times.
    fn push_txn(
        &self,
        new: &mut TxnList,
        r: Range,
        delay: Time,
        value: Option<Buf>,
    ) -> Result<(), SimError> {
        // A transaction past TIME'HIGH can never mature: dropped (lrm-checks.md).
        let Ok(time) = self.after(delay) else {
            return Ok(());
        };
        if new.last().is_some_and(|t| t.time >= time) {
            return Err(self.error(ErrorKind::InvalidAssign(
                "waveform delays not ascending".into(),
            )));
        }
        new.push(Txn {
            time,
            range: r,
            value,
        });
        Ok(())
    }

    fn schedule(
        &mut self,
        d: DriverId,
        r: Range,
        new: &mut TxnList,
        mode: DelayMode,
    ) -> Result<(), SimError> {
        self.flush_phantoms(d)?;
        let fail = |m: &str| self.error(ErrorKind::InvalidAssign(m.into()));
        let Some(first) = new.first() else {
            return Ok(()); // every element was past TIME'HIGH (push_txn)
        };
        let reject_from = match mode {
            DelayMode::Transport => None,
            DelayMode::Inertial { reject } => {
                let first_delay = first.time.since(self.sh.now);
                let reject = reject.map_or(first_delay, |r| r.quantize(self.sh.resolution));
                if reject > first_delay {
                    return Err(fail("pulse rejection limit exceeds the delay"));
                }
                Some(first.time.since(reject))
            }
        };
        if r.len == 0 {
            return Ok(()); // a null slice: nothing to drive
        }
        let local = self.own(d)?.local as usize;
        self.shut_direct(d);
        self.st.act |= ACT_ASSIGNED;
        self.st.scheduled.extend(new.iter().map(|t| (t.time, d)));
        self.st.waved = true;
        self.st.waveforms[local].schedule(r, reject_from, new);
        Ok(())
    }

    /// Add `r` to the sensitivity of the coming wait.
    #[inline(always)]
    pub fn wait_on(&mut self, r: impl Into<SigRef>) -> Result<(), SimError> {
        self.wait_on_kind(r.into(), ANY_EVENT)
    }

    /// `wait_on` of the one element `r` refers to, whose events resume the process only when
    /// they make edge `kind` (as `Ctx::edge_by`) true; events of the other ranges of the wait
    /// resume it as usual. The caller reads that edge itself (the signal keeps its history).
    /// Any event resumes it for a range of more or fewer than one element, with
    /// `Config::edge_triggers` off and for a process with an edge trigger of its own.
    #[inline]
    pub fn wait_on_edge(&mut self, r: impl Into<SigRef>, kind: u8) -> Result<(), SimError> {
        let r = r.into();
        let one = r.range.is_some_and(|x| x.len == 1 && x.offset < 1 << 30);
        self.wait_on_kind(r, if one { kind & 3 } else { ANY_EVENT })
    }

    #[inline(always)]
    fn wait_on_kind(&mut self, r: SigRef, kind: u8) -> Result<(), SimError> {
        let range = self.sig(r)?.1;
        // What was named again before is in `sens` now, ahead of this range.
        if self.st.matched != 0 {
            let st = &mut *self.st;
            st.sens
                .extend_from_slice(&st.sens_prev[..st.matched as usize]);
            st.matched = 0;
            st.again = false;
        }
        // Most waits name one signal: no room for four (the list becomes the previous one).
        if self.st.sens.capacity() == 0 {
            self.st.sens.reserve_exact(1);
        }
        self.st.sens.push((r.signal, range, kind));
        Ok(())
    }

    /// The coming wait resumes this process only in a cycle where the edge `kind` of the one
    /// element `r` refers to holds (`Inst::WaitEdge`): the kernel leaves it suspended for
    /// events of the other signals of the wait in other cycles. Ignored for a process whose
    /// edge trigger the elaborator made (it has one already) and for a range of more or fewer
    /// than one element.
    #[inline(always)]
    pub fn wait_edge(&mut self, r: impl Into<SigRef>, kind: u8) {
        let r = r.into();
        if self.st.known_edge.is_none()
            && let Some(x) = r.range
            && x.len == 1
            && x.offset < 1 << 30
        {
            self.st.wait_key = edge_key(r.signal, x.offset, kind);
        }
    }

    /// `wait_on` of one range, when it is the next of the ranges the last wait named, in the
    /// same order, with no timeout, and nothing was added to this one: the commit keeps the
    /// registered waiters and `sens` stays empty (a wait that ends after a part of them takes
    /// that part from the last one). `false` (nothing done) otherwise; the caller then uses
    /// `wait_on`.
    #[inline(always)]
    pub fn wait_on_again(&mut self, signal: SignalId, range: Range) -> bool {
        let st = &mut *self.st;
        if st.sens.is_empty()
            && st.deadline.is_none()
            && let Some(next) = st.sens_prev.get(st.matched as usize)
            && *next == (signal, range, ANY_EVENT)
        {
            st.matched += 1;
            st.again = st.matched as usize == st.sens_prev.len();
            return true;
        }
        false
    }

    /// The same wait as the last one (its sensitivity, no timeout), when that one had no
    /// timeout and nothing was added to this one: the commit keeps the registered waiters, as
    /// `wait_on_again` does. `false` (nothing done) otherwise; the caller then names the wait
    /// with `wait_on`.
    #[inline(always)]
    pub fn wait_same(&mut self) -> bool {
        let st = &mut *self.st;
        if st.sens.is_empty() && st.deadline.is_none() && !st.sens_prev.is_empty() {
            st.again = true;
            st.matched = st.sens_prev.len() as u32;
            return true;
        }
        false
    }

    /// Timeout of the coming wait, relative to now.
    /// A timeout past TIME'HIGH never expires (lrm-checks.md).
    #[inline]
    pub fn wait_for(&mut self, delay: Time) -> Result<(), SimError> {
        self.st.act |= ACT_SLOW;
        self.st.deadline = self.after(delay).ok();
        Ok(())
    }

    /// Timeout of the coming wait as an absolute time, to re-suspend a `wait until` with its
    /// original deadline.
    #[inline]
    pub fn wait_at(&mut self, deadline: Time) -> Result<(), SimError> {
        if deadline < self.sh.now {
            return Err(self.error(ErrorKind::DeadlineInPast { deadline }));
        }
        // The queued timeout is this one: the commit keeps it (a `wait until .. for` waits
        // again after an event that left its condition false).
        if self.st.armed == Some(deadline) && self.st.deadline.is_none() {
            self.st.act &= !ACT_TIMER;
            return Ok(());
        }
        self.st.act |= ACT_SLOW;
        self.st.deadline = Some(deadline);
        Ok(())
    }

    /// The process resumed because its timeout expired.
    #[inline]
    pub fn timed_out(&self) -> bool {
        self.st.timed_out
    }

    /// `report` / `assert`.
    pub fn report(&mut self, severity: Severity, msg: impl Into<String>) {
        self.report_as(self.pid, severity, msg);
    }

    /// `report` / `assert` of process `pid`, made by this one (a cycle region reporting for a
    /// member it runs): shown and committed as `pid`'s.
    pub fn report_as(&mut self, pid: ProcId, severity: Severity, msg: impl Into<String>) {
        let msg = msg.into();
        let live = match self.sh.live {
            Some(l) if self.live => {
                let name = &self.sh.names[pid.0 as usize];
                l.report(self.sh.now, self.sh.delta, name, severity, &msg);
                true
            }
            _ => false,
        };
        self.st.act |= ACT_SLOW;
        self.st
            .effects
            .push(Effect::Report(severity, msg, live, pid));
    }

    /// Buffered textio `OUTPUT` text, delivered to observers at commit in elaboration order
    /// (ordered with `report`). Disk files are not kernel state: their users are serial.
    pub fn output(&mut self, bytes: &[u8]) {
        let live = match self.sh.live {
            Some(l) if self.live => {
                l.output(bytes);
                true
            }
            _ => false,
        };
        self.st.act |= ACT_SLOW;
        self.st.effects.push(Effect::Output(bytes.to_vec(), live));
    }

    /// `std.env.stop`.
    pub fn stop(&mut self, status: i32) {
        self.st.act |= ACT_SLOW;
        self.st.effects.push(Effect::Stop(status));
    }

    /// `std.env.finish`.
    pub fn finish(&mut self, status: i32) {
        self.st.act |= ACT_SLOW;
        self.st.effects.push(Effect::Finish(status));
    }

    /// `s <= force [in|out] value;`
    pub fn force<'v>(
        &mut self,
        r: impl Into<SigRef>,
        mode: ForceMode,
        value: impl Into<ValueRef<'v>>,
    ) -> Result<(), SimError> {
        let op = make_op(
            self.sh.signals,
            r.into(),
            OpMode::Force(mode),
            Some(value.into()),
        )
        .map_err(|k| self.error(k))?;
        self.st.act |= ACT_SLOW;
        self.st.effects.push(Effect::Op(op));
        Ok(())
    }

    /// A deposit (VHPI `vhpiDepositPropagate` from a foreign subprogram the process calls):
    /// the driving value of `r` until a source next updates it, applied in the next cycle.
    pub fn deposit<'v>(
        &mut self,
        r: impl Into<SigRef>,
        value: impl Into<ValueRef<'v>>,
    ) -> Result<(), SimError> {
        let op = make_op(
            self.sh.signals,
            r.into(),
            OpMode::Deposit,
            Some(value.into()),
        )
        .map_err(|k| self.error(k))?;
        self.st.act |= ACT_SLOW;
        self.st.effects.push(Effect::Op(op));
        Ok(())
    }

    /// `s <= release [in|out];`
    pub fn release(&mut self, r: impl Into<SigRef>, mode: ForceMode) -> Result<(), SimError> {
        let op = make_op(self.sh.signals, r.into(), OpMode::Release(mode), None)
            .map_err(|k| self.error(k))?;
        self.st.act |= ACT_SLOW;
        self.st.effects.push(Effect::Op(op));
        Ok(())
    }
}

/// Up to 8 bytes padded with zeros, built in registers for the usual sizes (a variable-length
/// copy and a wide read of it straight after is a store-forwarding stall).
#[inline(always)]
fn pack8(b: &[u8]) -> [u8; 8] {
    if let Ok(x) = <[u8; 4]>::try_from(b) {
        return u64::from(u32::from_le_bytes(x)).to_le_bytes();
    }
    if let Ok(x) = <[u8; 8]>::try_from(b) {
        return x;
    }
    let mut v = [0u8; 8];
    for (d, s) in v.iter_mut().zip(b) {
        *d = *s;
    }
    v
}

/// Resolve a reference against the model: the signal must exist and the range must lie
/// within it (null ranges allowed).
#[inline(always)]
/// The four little-endian plane words of a 32-byte block.
fn words(b: &[u8; 32]) -> [u64; 4] {
    let (w, _) = b.as_chunks::<8>();
    std::array::from_fn(|k| u64::from_le_bytes(w[k]))
}

#[inline(always)]
pub(crate) fn check_ref(signals: &[Signal], r: SigRef) -> Result<(&Signal, Range), ErrorKind> {
    if let Some(s) = signals.get(r.signal.0 as usize) {
        let range = s.resolve(r.range);
        if range.offset.checked_add(range.len).is_some() && s.full().contains(range) {
            return Ok((s, range));
        }
    }
    Err(bad_ref(signals, r))
}

/// The error of a reference `check_ref` refused.
#[cold]
fn bad_ref(signals: &[Signal], r: SigRef) -> ErrorKind {
    let Some(s) = signals.get(r.signal.0 as usize) else {
        return ErrorKind::BadRef(format!("no signal {}", r.signal.0));
    };
    let range = s.resolve(r.range);
    ErrorKind::BadRef(format!(
        "elements {}+{} out of range for {} (length {})",
        range.offset, range.len, s.name, s.ty.len
    ))
}

/// Validate a force/release/deposit request.
pub(crate) fn make_op(
    signals: &[Signal],
    r: SigRef,
    mode: OpMode,
    value: Option<ValueRef<'_>>,
) -> Result<SignalOp, ErrorKind> {
    let (s, range) = check_ref(signals, r)?;
    let by_port = |m: ForceMode| match m {
        ForceMode::Default if s.out_port => ForceMode::Driving,
        ForceMode::Default => ForceMode::Effective,
        m => m,
    };
    let mode = match mode {
        OpMode::Force(m) => OpMode::Force(by_port(m)),
        OpMode::Release(m) => OpMode::Release(by_port(m)),
        m => m,
    };
    let value = match (mode, value) {
        (OpMode::Release(_), None) => None,
        (OpMode::Force(_) | OpMode::Deposit, Some(v)) => Some(
            Buf::from_ref(s.ty.elem, range.len as usize, v)
                .map_err(|m| ErrorKind::BadRef(format!("{}: {m}", s.name)))?,
        ),
        _ => return Err(ErrorKind::Internal("force/deposit without a value".into())),
    };
    Ok(SignalOp {
        signal: r.signal,
        range,
        mode,
        value,
    })
}
