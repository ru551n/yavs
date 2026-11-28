//! Which function calls the interpreter may answer from a memo (#701).
//!
//! A call of a pure function with plain data arguments gives the same result whenever the
//! arguments hold the same bytes, so the interpreter keeps the results of the calls it ran
//! and answers a repeat from them (`yavs-interp` `pmemo.rs`). This module decides, from the
//! code as lowered and the types, which functions qualify: [`Program::memo_sig`].
//!
//! A function qualifies when
//! - it is declared `pure`, not nested, cannot suspend, touches no shared state, counts no
//!   coverage and has no signal parameter;
//! - every parameter is an `in` scalar of a plain type or an `in` array of plain scalars (the
//!   bytes of its descriptor and elements are the key), and the result is one of those;
//! - its code (and that of every function it calls) reads nothing but its parameters, its own
//!   frame, constants and the package constants: no signal, instance data, enclosing frame,
//!   shared variable, clock, file, foreign or indirect call, and only natives that compute
//!   from their arguments;
//! - it is worth it: a loop, a call of another function or a body of some size. A body of a
//!   few instructions runs faster than the key is built.
//!
//! A `Report` is allowed: the interpreter notes that one executed during a call and stores
//! nothing for it, so a call that reports is run again every time.

use crate::{
    AddrSpace, Func, FuncFlags, FuncId, FuncKind, Inst, Mode, ParamClass, Program, RegTy, Ty, TyId,
    Width,
};

/// One argument or the result of a memoised function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoArg {
    /// One cell holding the value.
    Scalar,
    /// An array of plain scalars: the data address and the descriptor address (two cells for a
    /// parameter, a fat pair `[data, dope]` for a result).
    Array(MemoArr),
    /// A parameter of such an array whose descriptor's words are cells: four cells. A result:
    /// the data address, the words through `RetBounds`.
    Flat(MemoArr),
}

/// The shape of an array of plain scalars: what the bytes of a value are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoArr {
    pub dims: u8,
    /// Bit-planes (`ceil(n / 64)` blocks of 32 bytes), else `elem` bytes per element.
    pub logic: bool,
    pub elem: u8,
}

impl MemoArr {
    /// Bytes of the descriptor.
    pub fn desc_bytes(&self) -> usize {
        usize::from(self.dims) * crate::DOPE_DIM_BYTES as usize
    }

    /// Bytes of the elements of a value with the descriptor `desc` (`desc_bytes` long); `None`
    /// when the array is too large to count.
    pub fn data_bytes(&self, desc: &[u8]) -> Option<u64> {
        let mut n: u64 = 1;
        // (`DOPE_DIM_BYTES` is 24: three words a dimension.)
        for d in desc.as_chunks::<24>().0 {
            let w = d.as_chunks::<8>().0;
            let word = |i: usize| i64::from_le_bytes(w[i]);
            n = n.checked_mul(crate::dim_len(word(0), word(1), word(2) == 1)?)?;
        }
        if self.logic {
            n.div_ceil(64).checked_mul(32)
        } else {
            n.checked_mul(u64::from(self.elem))
        }
    }
}

/// What a call of a function can be memoised on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoSig {
    pub args: Vec<MemoArg>,
    pub ret: MemoArg,
    /// Cells of the argument list of a call.
    pub cells: u32,
    /// The function or one it calls has a loop, concatenates bytes, calls a native other than a
    /// cheap `ieee` one (`cheap_native`) or calls itself ([`Program::memo_sig`]): compiled callers probe only such
    /// functions, as a compiled body without any costs less than the probe.
    pub dear: bool,
}

/// A scalar of a plain type: an integer, physical, enumeration or real value in one cell.
fn plain_scalar(prog: &Program, t: TyId) -> bool {
    matches!(
        prog.types.get(t),
        Some(Ty::Int { .. } | Ty::Physical { .. } | Ty::Enum { .. } | Ty::Real)
    )
}

/// An array of plain scalars of type `t`.
pub(crate) fn plain_array(prog: &Program, t: TyId) -> Option<MemoArr> {
    let Some(Ty::Array { elem, dims, .. }) = prog.types.get(t) else {
        return None;
    };
    if !plain_scalar(prog, *elem) {
        return None;
    }
    let logic = Ty::logic_leaf(&prog.types, t).is_some();
    let elem = prog.types.get(*elem)?.elem_size()?;
    Some(MemoArr {
        dims: *dims,
        logic,
        elem: u8::try_from(elem).ok()?,
    })
}

/// An instruction a function may execute and still be memoised (`calls` collects the functions
/// it calls). With `reads`, also reading instance data, enclosing frames and `now`
/// ([`first_effect`]).
fn inst_ok(prog: &Program, i: &Inst, calls: &mut Vec<FuncId>, reads: bool) -> bool {
    match *i {
        Inst::AddrOf { space, .. } => match space {
            AddrSpace::Frame | AddrSpace::Const(_) | AddrSpace::Pkg(_) => true,
            AddrSpace::Inst | AddrSpace::Up(_) => reads,
            AddrSpace::Shared => false,
        },
        Inst::Call { func, .. } => {
            calls.push(func);
            true
        }
        Inst::CallNative { native, .. } => prog.natives.get(native).is_some_and(|n| {
            crate::native_is_pure(&n.symbol)
                || memo_pure(&n.symbol)
                || reads && n.symbol.starts_with("yavs.standard.now.")
        }),
        Inst::New { shared, .. } | Inst::NewFill { shared, .. } => !shared,
        Inst::Const { .. }
        | Inst::ConstF { .. }
        | Inst::Move { .. }
        | Inst::Select { .. }
        | Inst::CopyConst { .. }
        | Inst::Alloc { .. }
        | Inst::TempRoot { .. }
        | Inst::Load { .. }
        | Inst::Store { .. }
        | Inst::Copy { .. }
        | Inst::Fill { .. }
        | Inst::Pos { .. }
        | Inst::SlicePos { .. }
        | Inst::Index { .. }
        | Inst::Field { .. }
        | Inst::Bin { .. }
        | Inst::Un { .. }
        | Inst::FBin { .. }
        | Inst::FUn { .. }
        | Inst::Phys { .. }
        | Inst::IToF { .. }
        | Inst::FToI { .. }
        | Inst::FToIRange { .. }
        | Inst::Cmp { .. }
        | Inst::FCmp { .. }
        | Inst::Bool { .. }
        | Inst::LogicOp { .. }
        | Inst::LNum { .. }
        | Inst::LEq { .. }
        | Inst::LKey { .. }
        | Inst::MemEq { .. }
        | Inst::ArrCmp { .. }
        | Inst::LGet { .. }
        | Inst::LSet { .. }
        | Inst::LFill { .. }
        | Inst::LCopy { .. }
        | Inst::Cat { .. }
        | Inst::Check { .. }
        | Inst::FCheck { .. }
        | Inst::BinRange { .. }
        | Inst::MakeDope { .. }
        | Inst::DopeLen { .. }
        | Inst::BoundsLen { .. }
        | Inst::BoundsPos { .. }
        | Inst::BoundsSlice { .. }
        | Inst::RetBounds { .. }
        | Inst::TakeBounds { .. }
        | Inst::LayoutOf { .. }
        | Inst::SubtypeCheck { .. }
        | Inst::Br { .. }
        | Inst::CondBr { .. }
        | Inst::Case { .. }
        | Inst::Ret { .. }
        | Inst::Unreachable { .. }
        | Inst::NewFrame { .. }
        | Inst::Free { .. }
        | Inst::Deref { .. }
        | Inst::Report { .. }
        | Inst::Stmt => true,
        _ => false,
    }
}

/// A function body that computes from its arguments only, and the functions it calls.
fn body_ok(prog: &Program, f: &Func, calls: &mut Vec<FuncId>) -> bool {
    f.kind == FuncKind::Function
        && f.flags.contains(FuncFlags::PURE)
        && !f.flags.contains(FuncFlags::MAY_SUSPEND)
        && !f.flags.contains(FuncFlags::TOUCHES_SHARED)
        && !f.flags.contains(FuncFlags::TOUCHES_FILES)
        && !f.flags.contains(FuncFlags::HAS_COVER)
        && f.parent.is_none()
        && f.defined
        && !f.reg_ty.contains(&RegTy::Sig)
        && f.params.iter().all(|p| p.class == ParamClass::Value)
        && f.full().code.iter().all(|i| inst_ok(prog, i, calls, false))
}

/// The first instruction, as (function, index in its code), of `id` or of a function it calls that
/// does more than compute from its arguments, its frame, constants, package data, instance data,
/// enclosing frames and `now`: a call of a function apart from the simulation (a debugger's
/// condition, #364) whose instance data holds copies changes nothing outside it unless one of
/// them runs. Instructions are allowed by name as for memoising (`inst_ok`), anything else is
/// one; a function without code is one at index `None`.
pub fn first_effect(prog: &Program, id: FuncId) -> Option<(FuncId, Option<usize>)> {
    let (mut seen, mut work) = (vec![id], vec![id]);
    while let Some(id) = work.pop() {
        let Some(f) = prog.funcs.get(id) else {
            return Some((id, None));
        };
        if !f.defined {
            return Some((id, None));
        }
        let mut calls = Vec::new();
        for (k, i) in f.full().code.iter().enumerate() {
            if !inst_ok(prog, i, &mut calls, true) {
                return Some((id, Some(k)));
            }
        }
        for c in calls {
            if !seen.contains(&c) {
                seen.push(c);
                work.push(c);
            }
        }
    }
    None
}

/// Whether `f` and everything it calls compute from their arguments only. A call back to a
/// function being examined is taken as fine: the answer holds if every function of the cycle
/// passes. `ok` holds the functions found fine in this examination.
fn clean(prog: &Program, id: FuncId, ok: &mut Vec<FuncId>) -> bool {
    if ok.contains(&id) {
        return true;
    }
    let Some(f) = prog.funcs.get(id) else {
        return false;
    };
    ok.push(id);
    let mut calls = Vec::new();
    if body_ok(prog, f, &mut calls) && calls.into_iter().all(|c| clean(prog, c, ok)) {
        return true;
    }
    // A failure anywhere fails the examination: the callers' `ok` entries rested on this one.
    false
}

/// Whether a function is expensive enough that remembering its calls pays: it loops, calls
/// another function, or has a body of some size.
fn worth(f: &Func) -> bool {
    const SIZE: usize = 120;
    let code = &f.full().code;
    code.len() >= SIZE
        || code.iter().any(|i| matches!(i, Inst::Call { .. }))
        || f.blocks.iter().any(|(b, blk)| {
            code[blk.start as usize..blk.end as usize]
                .last()
                .is_some_and(|i| match *i {
                    Inst::Br { to } => to.0 <= b.0,
                    Inst::CondBr { t, f, .. } => t.0 <= b.0 || f.0 <= b.0,
                    _ => false,
                })
        })
}

/// Whether the blocks of `f` form a cycle (a jump to a lower block alone is none: blocks are
/// not in the order of the code).
fn cyclic(prog: &Program, f: &Func) -> bool {
    let f = f.full();
    let blocks: Vec<&[Inst]> = (f.blocks.iter())
        .map(|(_, b)| f.code.get(b.start as usize..b.end as usize).unwrap_or(&[]))
        .collect();
    let nb = blocks.len();
    let succ = |b: usize| -> Vec<usize> {
        let mut to = Vec::new();
        for i in blocks[b] {
            match i {
                Inst::Br { to: t } => to.push(t.0 as usize),
                Inst::CondBr { t, f: e, .. } => to.extend([t.0 as usize, e.0 as usize]),
                Inst::Case { table, .. } => {
                    if let Some(t) = prog.cases.get(*table) {
                        to.push(t.default.0 as usize);
                        to.extend(t.arms.iter().map(|a| a.2.0 as usize));
                    }
                }
                _ => {}
            }
        }
        to.retain(|&t| t < nb);
        to
    };
    // Depth-first from the entry: 1 on the path, 2 done.
    let mut state = vec![0u8; nb];
    if nb == 0 {
        return false;
    }
    let mut stack = vec![(0usize, succ(0), 0usize)];
    state[0] = 1;
    while let Some((b, next, k)) = stack.last_mut() {
        match next.get(*k).copied() {
            Some(t) => {
                *k += 1;
                match state[t] {
                    1 => return true,
                    0 => {
                        state[t] = 1;
                        stack.push((t, succ(t), 0));
                    }
                    _ => {}
                }
            }
            None => {
                state[*b] = 2;
                stack.pop();
            }
        }
    }
    false
}

/// Whether `id` or a function it calls, at any depth, has a loop, concatenates bytes, calls a
/// native other than a cheap `ieee` one (`cheap_native`), or calls itself (`path`: the calls being looked at, `cheap`:
/// the functions found cheap): work a compiled body does not do in a few instructions.
fn dear(prog: &Program, id: FuncId, path: &mut Vec<FuncId>, cheap: &mut Vec<FuncId>) -> bool {
    let id = prog.base_of(id);
    if path.contains(&id) {
        return true;
    }
    if cheap.contains(&id) {
        return false;
    }
    let Some(f) = prog.funcs.get(id) else {
        return false;
    };
    path.push(id);
    let dear = cyclic(prog, f)
        || f.full().code.iter().any(|i| match *i {
            Inst::Call { func, .. } => dear(prog, func, path, cheap),
            Inst::CallNative { native, .. } => prog
                .natives
                .get(native)
                .is_none_or(|n| !cheap_native(&n.symbol)),
            // (A concatenation of logic arrays is made in place too, one of bytes is a call.)
            Inst::Cat { logic, .. } => !logic,
            _ => false,
        });
    path.pop();
    if !dear {
        cheap.push(id);
    }
    dear
}

/// A native `ieee` gate, conversion or comparison: compiled code computes most of them in place
/// for a few instructions. Arithmetic, shifts and resizing cost more (wide operands are calls).
fn cheap_native(symbol: &str) -> bool {
    use crate::ieee::Op;
    crate::ieee::symbol_key(symbol)
        .and_then(crate::ieee::parse)
        .is_some_and(|op| {
            matches!(
                op,
                Op::Gate(_)
                    | Op::VecGate(_)
                    | Op::Not
                    | Op::VecNot
                    | Op::Reduce(_)
                    | Op::NumGate(_)
                    | Op::NumNot
                    | Op::Conv(..)
                    | Op::To01
                    | Op::Truthy
                    | Op::IsX(_)
                    | Op::Edge(_)
                    | Op::Match
                    | Op::MatchEq { .. }
                    | Op::ToInteger { .. }
                    | Op::ToUnsigned
                    | Op::ToSigned
                    | Op::Compare { .. }
            )
        })
}

impl Program {
    /// What the calls of function `id` can be memoised on, if they can (see the module).
    pub fn memo_sig(&self, id: FuncId) -> Option<&MemoSig> {
        // (A copy of a subprogram answers to the same calls.)
        let id = self.base_of(id);
        let raw = self.funcs.get(id)?;
        raw.memo
            .get_or_init(|| self.work_out_sig(id, raw))
            .as_deref()
    }

    /// Whether calls of `id` stay calls: the memo can answer them and the function loops and
    /// calls, a scan an inlined copy would run at every call (the inliner, `opt::inline`). A
    /// small loop of its own (a count of ones) is inlined as before.
    pub fn memo_keeps_call(&self, id: FuncId) -> bool {
        self.memo_sig(id).is_some()
            && (self.funcs.get(self.base_of(id))).is_some_and(|f| {
                cyclic(self, f) && f.full().code.iter().any(|i| matches!(i, Inst::Call { .. }))
            })
    }

    fn work_out_sig(&self, id: FuncId, f: &Func) -> Option<Box<MemoSig>> {
        // The header decides most functions without decoding a body.
        if f.kind != FuncKind::Function
            || !f.flags.contains(FuncFlags::PURE)
            || f.flags.contains(FuncFlags::MAY_SUSPEND)
            || f.flags.contains(FuncFlags::TOUCHES_SHARED)
            || f.flags.contains(FuncFlags::TOUCHES_FILES)
        {
            return None;
        }
        let ret = match f.ret_ty? {
            t if plain_scalar(self, t) => MemoArg::Scalar,
            t if f.ret_flat => MemoArg::Flat(plain_array(self, t)?),
            t => MemoArg::Array(plain_array(self, t)?),
        };
        let mut args = Vec::new();
        let mut cells = 0;
        let mut ps = f.params.iter().peekable();
        while let Some(p) = ps.next() {
            if p.mode != Mode::In || p.width != Width::B8 {
                return None;
            }
            if let Some(t) = p.arr.filter(|_| p.flat) {
                // The three words of the descriptor follow the data cell.
                for k in 1..=3 {
                    let d = ps.next()?;
                    if d.slot != p.slot + 8 * k || d.mode != Mode::In || d.width != Width::B8 {
                        return None;
                    }
                }
                args.push(MemoArg::Flat(plain_array(self, t)?));
                cells += 4;
            } else if let Some(t) = p.arr {
                // The descriptor cell follows the data cell.
                let d = ps.next()?;
                if d.slot != p.slot + 8 || d.mode != Mode::In || d.width != Width::B8 {
                    return None;
                }
                args.push(MemoArg::Array(plain_array(self, t)?));
                cells += 2;
            } else if p.ty.is_some_and(|t| plain_scalar(self, t)) {
                args.push(MemoArg::Scalar);
                cells += 1;
            } else {
                return None;
            }
        }
        if !worth(f) || !clean(self, id, &mut Vec::new()) {
            return None;
        }
        let dear = dear(self, id, &mut Vec::new(), &mut Vec::new());
        Some(Box::new(MemoSig {
            args,
            ret,
            cells,
            dear,
        }))
    }
}

/// The two-state and start-value maps of `--two-state` and `--init-x`: they compute from their
/// arguments and the run's `--init-x` setting, so a call repeats within a run, but a package's
/// stored state must not keep what one run's setting gave.
fn memo_pure(symbol: &str) -> bool {
    symbol.starts_with("yavs.two.") || symbol == "yavs.init.x"
}

/// Whether the native `symbol` only computes from its arguments and the heap: package
/// initialisation that calls any other (files, the environment, clocks, assert state,
/// reflection) is not stored (`SharedState::tainted`, #407), and a function that calls one is
/// not memoised. A symbol not named here is not pure.
pub fn native_is_pure(symbol: &str) -> bool {
    if symbol.starts_with("yavs.ieee.") || symbol.starts_with("yavs.attr.") {
        return true;
    }
    if let Some(r) = symbol.strip_prefix("yavs.implicit.") {
        let family = r.split('.').next().unwrap_or(r);
        return !(family.starts_with("file_")
            || matches!(family, "read" | "write" | "flush" | "endfile"));
    }
    if let Some(r) = symbol.strip_prefix("yavs.textio.") {
        let op = r.split('.').next().unwrap_or(r);
        return !matches!(op, "readline" | "writeline" | "tee");
    }
    if let Some(r) = symbol.strip_prefix("yavs.env.") {
        return r.starts_with("to_string.")
            || r.starts_with("add.")
            || r.starts_with("sub.")
            || r.starts_with("tool_")
            || matches!(
                r.split('.').next().unwrap_or(r),
                "vhdl_version" | "resolution_limit"
            );
    }
    false
}
