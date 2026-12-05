//! Sequential statements (DESIGN.md "Sequential statements") and the statements of implicit
//! processes.

use yavs_diag::Span;
use yavs_ir::{
    BlockId, CaseTable, CmpOp, Dir, DriveMode, Inst, IntOp, Reg, RegTy, StmtKind, Width,
};
use yavs_ir::{CheckKind, CovArm, Ty};
use yavs_sem::decl::DeclKind;
use yavs_sem::hir::{
    AttrPrefix, Choice, ChoiceSet, Delay, ExprKind, LoopScheme, Lsp, LspStep, ObjRoot, Rhs,
    StmtKind as H, Target, Waveform,
};
use yavs_sem::stat::{ConstValue, Elems};
use yavs_sem::types::{Direction, RangeC, TypeKind};
use yavs_sem::{ExprId, StmtId, TypeId};

use crate::expr::{Dr, Place};
use crate::func::Fx;
use crate::{Failed, Obj, R, Space, ty};

/// The callback of `walk_agg`: the hit, its sub-value for each value walked, their subtype.
type HitFn<'f, F> = &'f mut dyn FnMut(&mut F, Hit, &[crate::expr::V], yavs_sem::SubtypeId) -> R<()>;
/// The callback of one level of a matrix walk: a scalar target element and its path.
type LeafFn<'f, F> = &'f mut dyn FnMut(&mut F, ExprId, &[i64]) -> R<()>;

/// What `walk_agg` hands to its callback (#350).
enum Hit {
    /// A target element that is not an aggregate.
    Leaf(ExprId),
    /// An aggregate target of a one-dimensional array of scalars, and its type.
    Flat(ExprId, TypeId),
}

fn ir_kind(k: &H) -> StmtKind {
    match k {
        H::Wait { .. } => StmtKind::Wait,
        H::Assert { .. } | H::ConcAssert { .. } => StmtKind::Assert,
        H::Report { .. } => StmtKind::Report,
        H::SignalAssign { .. } | H::ConcSignalAssign { .. } => StmtKind::SigAssign,
        H::VarAssign { .. } => StmtKind::VarAssign,
        H::ProcCall(_) | H::ConcProcCall { .. } => StmtKind::Call,
        H::If { .. } => StmtKind::If,
        H::Case { .. } => StmtKind::Case,
        H::Loop { .. } => StmtKind::Loop,
        H::Next { .. } => StmtKind::Next,
        H::Exit { .. } => StmtKind::Exit,
        H::Return(_) => StmtKind::Return,
        _ => StmtKind::Null,
    }
}

impl Fx<'_, '_> {
    /// Where an arm's body starts: its first statement.
    fn body_pos(&self, body: &[StmtId]) -> Option<Span> {
        body.first().map(|&s| self.db.stmts[s].span)
    }

    /// Where the waveform of a conditional or selected assignment arm starts.
    fn wave_pos(&self, w: &Waveform) -> Option<Span> {
        match w {
            Waveform::Elements(e) => e.first()?.value.map(|v| self.db.exprs[v].span),
            Waveform::Unaffected => None,
        }
    }

    /// What names the arm of a `case` alternative or selected assignment in coverage reports:
    /// its choices from the first to the last in the source.
    fn choice_arm(&self, set: &ChoiceSet) -> CovArm {
        if matches!(&*set.choices, [Choice::Others]) {
            return CovArm::Others;
        }
        let at = |e: &ExprId| self.db.exprs[*e].span;
        let spans = set.choices.iter().flat_map(|c| match c {
            Choice::Expr(e) => vec![at(e)],
            Choice::Range(RangeC::Explicit { left, right, .. }) => vec![at(left), at(right)],
            Choice::Range(
                RangeC::Attr {
                    prefix: AttrPrefix::Expr(e),
                    ..
                }
                | RangeC::Record(e),
            ) => vec![at(e)],
            _ => vec![],
        });
        CovArm::Choice(spans.reduce(|a, b| Span {
            file: a.file,
            start: a.start.min(b.start),
            end: a.end.max(b.end),
        }))
    }

    /// Lower `stmts` in order; every failing statement reports, the rest still lower.
    pub fn stmts(&mut self, stmts: &[StmtId]) -> R<()> {
        let mut ok = true;
        for &s in stmts {
            ok &= self.stmt(s).is_ok();
        }
        if ok { Ok(()) } else { Err(Failed) }
    }

    pub fn stmt(&mut self, id: StmtId) -> R<()> {
        let s = &self.db.stmts[id];
        // What runs inside this statement is under the arm being lowered around it.
        let saved = (self.cov_parent, self.cov_arm);
        self.cov_parent = self.cov_arm;
        self.stmt_start(ir_kind(&s.kind), s.span);
        let r = self.stmt_kind(id);
        (self.cov_parent, self.cov_arm) = saved;
        r
    }

    /// The statement's code, after its `Stmt` marker.
    pub fn stmt_kind(&mut self, id: StmtId) -> R<()> {
        let db = self.db;
        let s = &db.stmts[id];
        let span = s.span;
        match &s.kind {
            H::Null => Ok(()),
            H::VarAssign { target, rhs } => self.var_assign(target, rhs, span),
            H::ConcSignalAssign {
                target,
                delay,
                rhs,
                guarded: true,
                ..
            } => self.guarded_assign(target, delay, rhs, span),
            H::SignalAssign { target, delay, rhs }
            | H::ConcSignalAssign {
                target, delay, rhs, ..
            } => self.sig_assign(target, delay, rhs, span),
            H::Assert {
                cond,
                report,
                severity,
            }
            | H::ConcAssert {
                cond,
                report,
                severity,
                ..
            } => {
                if self.dropped_here() {
                    return Ok(());
                }
                let c = self.assert_cond(*cond)?;
                let (fail, ok) = (self.block(), self.block());
                self.branch(c, ok, fail);
                self.at(fail);
                self.report(*report, *severity, 2, span)?;
                self.jump(ok);
                self.at(ok);
                Ok(())
            }
            H::Report { .. } if self.dropped_here() => Ok(()),
            H::Report { report, severity } => self.report(Some(*report), *severity, 0, span),
            H::ProcCall(c) | H::ConcProcCall { call: c, .. } => {
                // 10.2: a function calls no procedure that waits; sem decides it within one
                // unit, here every body is known (#823).
                if self.kind == yavs_ir::FuncKind::Function
                    && let Some(w) = self.db.procedure_waits(c.callee)
                {
                    let name = &self.db.decls[c.callee].name;
                    self.cx.diags.push(
                        yavs_diag::Diagnostic::error(
                            yavs_sem::diag::BAD_WAIT,
                            format!(
                                "procedure `{name}` contains a `wait` and is called by function `{}`",
                                self.name
                            ),
                        )
                        .with_primary(c.span, "called here")
                        .with_secondary(w, "the `wait`")
                        .with_note(
                            "LRM 10.2, 11.3: a wait statement cannot appear in a procedure whose parent is a function or a process with a sensitivity list",
                        ),
                    );
                    return Err(Failed);
                }
                self.call(c.callee, &c.args, c.method_of, None, c.span)?;
                if self.two && c.method_of.is_none() {
                    self.two_outs(c.callee, &c.args)?;
                }
                Ok(())
            }
            H::If { branches, else_ } => {
                let at = self.cur;
                let j = self.block();
                for (k, (c, body)) in branches.iter().enumerate() {
                    if k > 0 {
                        // Run-time errors of the condition point at it, not at the previous
                        // branch's last statement (#872).
                        self.fb.locate(StmtKind::Implicit, self.db.exprs[*c].span);
                    }
                    let label = CovArm::Cond(self.db.exprs[*c].span);
                    let c = self.cond_expr(*c)?;
                    let (t, f) = (self.block(), self.block());
                    self.branch(c, t, f);
                    self.at(t);
                    self.cover_branch(at, k as u32, label, None);
                    let r = self.stmts(body);
                    if self.live {
                        self.jump(j);
                    }
                    self.at(f);
                    r?;
                }
                // The `else` arm, written or not.
                let label = if else_.is_some() {
                    CovArm::Else
                } else {
                    CovArm::Implicit
                };
                let pos = else_.as_deref().and_then(|b| self.body_pos(b));
                self.cover_branch(at, branches.len() as u32, label, pos);
                if let Some(body) = else_ {
                    self.stmts(body)?;
                }
                if self.live {
                    self.jump(j);
                }
                self.at(j);
                Ok(())
            }
            H::Case {
                expr,
                matching,
                alts,
            } => {
                let sets: Vec<&ChoiceSet> = alts.iter().map(|a| &a.0).collect();
                let blocks = self.case_blocks(*expr, *matching, &sets, span)?;
                let at = self.cur;
                let j = self.block();
                let mut ok = true;
                for (k, ((set, body), b)) in alts.iter().zip(blocks).enumerate() {
                    self.at(b);
                    let label = self.choice_arm(set);
                    let pos = self.body_pos(body);
                    self.cover_branch(at, k as u32, label, pos);
                    ok &= self.stmts(body).is_ok();
                    if self.live {
                        self.jump(j);
                    }
                }
                self.at(j);
                if ok { Ok(()) } else { Err(Failed) }
            }
            H::Loop { scheme, body, .. } => self.loop_(id, scheme, body, span),
            H::Next { loop_, when } | H::Exit { loop_, when } => {
                let Some(&(_, next, exit)) = self.loops.iter().rev().find(|l| l.0 == *loop_) else {
                    return Err(self.cx.ice(span, "next/exit outside its loop"));
                };
                let to = if matches!(s.kind, H::Next { .. }) {
                    next
                } else {
                    exit
                };
                match when {
                    Some(c) => {
                        let c = self.cond_expr(*c)?;
                        let cont = self.block();
                        self.branch(c, to, cont);
                        self.at(cont);
                    }
                    None => self.jump(to),
                }
                Ok(())
            }
            H::Return(v) => self.return_(*v, span),
            H::Wait { on, until, timeout } => self.wait(on, *until, *timeout, span),
            H::SeqBlock { scope, body } => {
                self.decls(*scope)?;
                self.stmts(body)
            }
            H::Force { target, mode, rhs } => self.force(target, *mode, rhs, span),
            H::Release { target, mode } => self.release(target, *mode, span),
            _ => Err(self
                .cx
                .ice(span, "concurrent statement in a sequential region")),
        }
    }

    /// Branch on `expr` to one new block per choice set (LRM 10.9); the current block is
    /// closed. A value no choice covers is a runtime error (sem checks coverage, so only an
    /// out-of-subtype value can get there).
    pub(crate) fn case_blocks(
        &mut self,
        expr: ExprId,
        matching: bool,
        sets: &[&ChoiceSet],
        span: Span,
    ) -> R<Vec<BlockId>> {
        let db = self.db;
        let array = ty::is_array(db, db.base(db.exprs[expr].subtype));
        if matching
            || array
            || sets.iter().any(|s| {
                s.intervals.is_none() && !s.choices.iter().all(|c| matches!(c, Choice::Others))
            })
        {
            return self.case_chain(expr, matching, sets, span);
        }
        let v = self.scalar_expr(expr)?;
        let mut arms = Vec::new();
        let mut default = None;
        let mut blocks = Vec::new();
        for set in sets {
            let b = self.block();
            blocks.push(b);
            let others = set.choices.iter().any(|c| matches!(c, Choice::Others));
            if others {
                default = Some(b);
            }
            match &set.intervals {
                Some(iv) => arms.extend(iv.iter().map(|&(lo, hi)| (lo, hi, b))),
                None if others => {}
                None => {
                    return Err(self
                        .cx
                        .unsupported(span, "choices that are not locally static"));
                }
            }
        }
        // `--two-state`: `'L'` and `'H'` choices take `0` and `1` (A65), the first choice in
        // source order that names the value either way wins, as in the region.
        if self.two && db.is_std_ulogic(db.base(db.exprs[expr].subtype)) {
            for c in [2, 3] {
                let hit = |&(lo, hi, _): &(i64, i64, BlockId)| {
                    (lo..=hi).contains(&c) || (lo..=hi).contains(&(c + 4))
                };
                let Some(&(_, _, b)) = arms.iter().find(|a| hit(a)) else {
                    continue;
                };
                arms = arms
                    .into_iter()
                    .flat_map(|(lo, hi, x)| [(lo, hi.min(c - 1), x), (lo.max(c + 1), hi, x)])
                    .filter(|&(lo, hi, _)| lo <= hi)
                    .collect();
                arms.push((c, c, b));
            }
        }
        let missing = default.is_none();
        let default = default.unwrap_or_else(|| self.block());
        arms.sort_by_key(|a| a.0);
        let table = self.fb.program().case_table(CaseTable { arms, default });
        self.term(Inst::Case { v, table });
        if missing {
            self.at(default);
            let what = self.msg("case expression value not covered by any choice", Dir::To);
            self.term(Inst::Unreachable { what });
        }
        Ok(blocks)
    }

    /// `case` by comparing with each choice in order: arrays (LRM 10.9, choices of the
    /// expression's length), matching `case?` (`?=` on BIT and STD_ULOGIC elements) and
    /// choices that are not locally static.
    fn case_chain(
        &mut self,
        expr: ExprId,
        matching: bool,
        sets: &[&ChoiceSet],
        span: Span,
    ) -> R<Vec<BlockId>> {
        let db = self.db;
        let t = db.base(db.exprs[expr].subtype);
        let array = ty::is_array(db, t);
        let v = self.expr(expr)?;
        if array {
            self.case_length_check(v, sets, span)?;
        }
        let blocks: Vec<BlockId> = sets.iter().map(|_| self.block()).collect();
        let keys = if array && !matching {
            self.case_keys(t, sets, span)?
        } else {
            None
        };
        if let Some((n, keys)) = &keys {
            let mut arms: Vec<_> = keys
                .iter()
                .flat_map(|(_, k, s)| k.map(|k| (k, k, blocks[*s])))
                .collect();
            arms.sort_by_key(|a| a.0);
            let (d, _) = self.arr(v, span)?;
            let cnt = self.int(*n);
            let key = self.reg(RegTy::I64);
            self.emit(Inst::LKey {
                dst: key,
                a: d,
                n: cnt,
            });
            let default = self.block();
            let table = self.fb.program().case_table(CaseTable { arms, default });
            self.term(Inst::Case { v: key, table });
            self.at(default);
        }
        let mut default = None;
        for (set, &b) in sets.iter().zip(&blocks) {
            for c in set.choices.iter() {
                let hit = match c {
                    Choice::Others => {
                        default = Some(b);
                        continue;
                    }
                    // Dispatched by its key above.
                    Choice::Expr(e)
                        if keys.as_ref().is_some_and(|(_, ks)| {
                            ks.iter().any(|(x, k, _)| x == e && k.is_some())
                        }) =>
                    {
                        continue;
                    }
                    Choice::Expr(e) => {
                        // `--two-state`: a choice keeps its literal's meaning (A74).
                        if self.two {
                            self.two_keep_cmp(*e, matching);
                        }
                        let cv = self.expr(*e)?;
                        match (array, matching) {
                            (true, false) => self.array_cmp(CmpOp::Eq, v, cv, t, span)?,
                            (true, true) => self.array_match(v, cv, t, span)?,
                            (false, m) => {
                                let a = self.scal(v, span)?;
                                let b = self.scal(cv, span)?;
                                if m {
                                    self.match_scalar(a, b, t, span)?
                                } else {
                                    self.cmp(CmpOp::Eq, a, b)
                                }
                            }
                        }
                    }
                    Choice::Range(rc) if !array => {
                        let a = self.scal(v, span)?;
                        let r = self.range(rc, span)?;
                        let (lo, hi) = self.low_high(r);
                        let ge = self.cmp(CmpOp::Ge, a, lo);
                        let le = self.cmp(CmpOp::Le, a, hi);
                        let dst = self.reg(RegTy::I64);
                        self.emit(Inst::Bool {
                            op: yavs_ir::BoolOp::And,
                            dst,
                            a: ge,
                            b: le,
                        });
                        dst
                    }
                    _ => return Err(self.cx.ice(span, "choice kind in a case statement")),
                };
                let next = self.block();
                self.branch(hit, b, next);
                self.at(next);
            }
        }
        match default {
            Some(b) => self.jump(b),
            None => {
                let what = self.msg("case expression value not covered by any choice", Dir::To);
                self.term(Inst::Unreachable { what });
            }
        }
        Ok(blocks)
    }

    /// An array `case` that can dispatch on `Inst::LKey`: logic elements, at most 63 of them, every
    /// choice a known constant of one length. The length and per choice its key (`None`: holds
    /// other values than '0' and '1', which stays a compare) and set. `None` otherwise, also
    /// for a repeated key, which only the compares in order define.
    #[allow(clippy::type_complexity)]
    fn case_keys(
        &mut self,
        t: TypeId,
        sets: &[&ChoiceSet],
        span: Span,
    ) -> R<Option<(i64, Vec<(ExprId, Option<i64>, usize)>)>> {
        let db = self.db;
        let tid = self.ty(t, span)?;
        if !self.is_logic(tid) {
            return Ok(None);
        }
        let bias = self.code_bias(tid) as u8;
        let mut len = None;
        let mut out = Vec::new();
        for (s, set) in sets.iter().enumerate() {
            for c in set.choices.iter() {
                let Choice::Expr(e) = c else {
                    if matches!(c, Choice::Others) {
                        continue;
                    }
                    return Ok(None);
                };
                let Some(ConstValue::Array(a)) = db.value(*e) else {
                    return Ok(None);
                };
                // Element 0 of the planes is the last element of the constant, as in `konst`.
                let mut codes: Vec<u8> = Vec::new();
                match &a.elems {
                    Elems::Bytes(b) => codes.extend(b.iter().rev().map(|&x| x + bias)),
                    Elems::Runs(runs) => {
                        for (n, c) in runs.iter().rev() {
                            let Some(x) = ty::cell(c) else {
                                return Ok(None);
                            };
                            if *n > 63 {
                                return Ok(None);
                            }
                            codes.extend(std::iter::repeat_n(x as u8 + bias, *n as usize));
                        }
                    }
                }
                // `--two-state`: `'L'` and `'H'` choices are `0` and `1` (A65).
                if self.two {
                    for c in codes.iter_mut().filter(|c| matches!(c, 6 | 7)) {
                        *c -= 4;
                    }
                }
                let n = codes.len() as i64;
                if !(1..=63).contains(&n) || len.is_some_and(|l| l != n) {
                    return Ok(None);
                }
                len = Some(n);
                let key = codes.iter().enumerate().try_fold(0i64, |k, (i, &c)| {
                    matches!(c, 2 | 3).then(|| k | i64::from(c & 1) << i)
                });
                out.push((*e, key, s));
            }
        }
        let mut seen: Vec<i64> = out.iter().filter_map(|x| x.1).collect();
        seen.sort_unstable();
        if seen.windows(2).any(|w| w[0] == w[1]) {
            return Ok(None);
        }
        Ok(len.map(|n| (n, out)))
    }

    /// The expression of an array `case` has the choices' length (LRM 10.9, all choices have
    /// one); a value of another length is a run-time error, not a missed choice.
    fn case_length_check(&mut self, v: crate::expr::V, sets: &[&ChoiceSet], span: Span) -> R<()> {
        let Some(first) = sets
            .iter()
            .flat_map(|s| s.choices.iter())
            .find_map(|c| match c {
                Choice::Expr(e) => Some(*e),
                _ => None,
            })
        else {
            return Ok(());
        };
        let cv = self.expr(first)?;
        let (_, vp) = self.arr(v, span)?;
        let (_, cp) = self.arr(cv, span)?;
        let (lv, lc) = (self.dope_len(vp), self.dope_len(cp));
        let what = self
            .fb
            .program()
            .check_msg_for("case choice", Dir::To, "expression");
        self.emit(Inst::Check {
            kind: yavs_ir::CheckKind::Length,
            v: lv,
            lo: lc,
            hi: lc,
            what,
        });
        Ok(())
    }

    /// The `?=` class of a plane code: 0 for '0'/'L', 1 for '1'/'H', 2 for '-', 3 otherwise.
    fn match_class(&mut self, code: Reg) -> Reg {
        let tab = self
            .fb
            .program()
            .konst(yavs_ir::ConstData::Bytes(vec![3, 3, 0, 1, 3, 3, 0, 1, 2]));
        let base = self.reg(RegTy::Ptr);
        self.emit(Inst::AddrOf {
            dst: base,
            space: yavs_ir::AddrSpace::Const(tab),
            off: 0,
        });
        let a = self.reg(RegTy::Ptr);
        self.emit(Inst::Index {
            dst: a,
            base,
            pos: code,
            stride: 1,
        });
        self.load(a, Width::B1, RegTy::I64)
    }

    /// Whether two plane codes match under `?=` (a '-' matches anything, metavalues nothing).
    fn match_codes(&mut self, a: Reg, b: Reg) -> Reg {
        let ca = self.match_class(a);
        let cb = self.match_class(b);
        let two = self.int(2);
        let wa = self.cmp(CmpOp::Eq, ca, two);
        let wb = self.cmp(CmpOp::Eq, cb, two);
        let eq = self.cmp(CmpOp::Eq, ca, cb);
        let meta = self.cmp(CmpOp::Lt, ca, two);
        let same = self.reg(RegTy::I64);
        self.emit(Inst::Bool {
            op: yavs_ir::BoolOp::And,
            dst: same,
            a: eq,
            b: meta,
        });
        let w = self.reg(RegTy::I64);
        self.emit(Inst::Bool {
            op: yavs_ir::BoolOp::Or,
            dst: w,
            a: wa,
            b: wb,
        });
        let dst = self.reg(RegTy::I64);
        self.emit(Inst::Bool {
            op: yavs_ir::BoolOp::Or,
            dst,
            a: w,
            b: same,
        });
        dst
    }

    /// `?=` on scalars of type `t` (BIT, STD_ULOGIC; positions in, plane codes compared).
    fn match_scalar(&mut self, a: Reg, b: Reg, t: yavs_sem::TypeId, span: Span) -> R<Reg> {
        let tid = self.ty(t, span)?;
        if yavs_ir::Ty::logic_leaf(self.fb.program().types(), tid).is_none() {
            return Err(self.cx.unsupported(
                span,
                "matching case over types other than BIT and STD_ULOGIC",
            ));
        }
        let bias = self.code_bias(tid);
        let a = self.enc(a, bias);
        let b = self.enc(b, bias);
        Ok(self.match_codes(a, b))
    }

    /// `?=` on two arrays of BIT or STD_ULOGIC elements: equal lengths and every element matches.
    fn array_match(
        &mut self,
        a: crate::expr::V,
        b: crate::expr::V,
        t: yavs_sem::TypeId,
        span: Span,
    ) -> R<Reg> {
        let tid = self.ty(t, span)?;
        let leaf = yavs_ir::Ty::logic_leaf(self.fb.program().types(), tid);
        if leaf.is_none() {
            return Err(self.cx.unsupported(
                span,
                "matching case over arrays other than BIT and STD_ULOGIC vectors",
            ));
        }
        // BIT has no metavalue: a choice matches when it is equal (LRM 9.2.3, 10.9).
        if leaf == Some(yavs_ir::LogicKind::Bit) {
            return self.array_cmp(CmpOp::Eq, a, b, t, span);
        }
        let (ad, ap) = self.arr(a, span)?;
        let (bd, bp) = self.arr(b, span)?;
        // A choice matches when `?=` gives '1' (LRM 10.9): one call of the native of the predefined
        // `?=` of std_ulogic vectors (word by word, its metavalue and '-' rules) instead of a loop
        // over the elements. The lengths are equal (`case_length_check`).
        let elem = ty::array_of(self.db, t).map(|(e, _)| e);
        if !self.cx.opts.no_native_ieee
            && leaf == Some(yavs_ir::LogicKind::StdULogic)
            && let Some(elem) = elem
        {
            let sym = yavs_ir::ieee::implicit_native(
                "yavs.implicit.meq.ieee.std_logic_1164.std_ulogic_vector",
            )
            .ok_or_else(|| self.cx.ice(span, "no native of `?=` of std_ulogic_vector"))?;
            let (l1, r1, d1) = self.dope_bounds(ap);
            let (l2, r2, d2) = self.dope_bounds(bp);
            let cells = [ad, l1, r1, d1, bd, l2, r2, d2];
            let Some(crate::expr::V::S(m)) = self.native(&sym, None, &cells, Some(elem), span)?
            else {
                return Err(self.cx.ice(span, "`?=` of std_ulogic_vector is no scalar"));
            };
            let one = self.int(3);
            return Ok(self.cmp(CmpOp::Eq, m, one));
        }
        let la = self.dope_len(ap);
        let lb = self.dope_len(bp);
        let r = self.cmp(CmpOp::Eq, la, lb);
        let (body, done) = (self.block(), self.block());
        self.branch(r, body, done);
        self.at(body);
        self.for_n(la, |fx, i| {
            let ea = fx.reg(RegTy::I64);
            fx.emit(Inst::LGet {
                dst: ea,
                base: ad,
                idx: i,
            });
            let eb = fx.reg(RegTy::I64);
            fx.emit(Inst::LGet {
                dst: eb,
                base: bd,
                idx: i,
            });
            let m = fx.match_codes(ea, eb);
            let both = fx.reg(RegTy::I64);
            fx.emit(Inst::Bool {
                op: yavs_ir::BoolOp::And,
                dst: both,
                a: r,
                b: m,
            });
            fx.emit(Inst::Move { dst: r, src: both });
            Ok(())
        })?;
        self.jump(done);
        self.at(done);
        Ok(r)
    }

    /// A guarded concurrent assignment (LRM 11.6): assign while GUARD is true; otherwise
    /// disconnect the drivers of a guarded (`bus` or `register`) target.
    fn guarded_assign(
        &mut self,
        target: &Target,
        delay: &Delay,
        rhs: &Rhs<Waveform>,
        span: Span,
    ) -> R<()> {
        let db = self.db;
        let Some(g) = self.guard else {
            return Err(self
                .cx
                .ice(span, "guarded assignment outside a guarded block"));
        };
        // GUARD itself (11.6): it changes in the cycle of its condition (14.7.4), and it keeps
        // its value while no signal of the condition is active, which `'event` would not.
        let c = self.sig_of(g, span)?;
        let raw = self.reg(RegTy::I64);
        self.emit(Inst::SigReadScalar { dst: raw, sig: c });
        let tid = self.decl_ty(g, span)?;
        let bias = self.code_bias(tid);
        let c = self.dec(raw, bias);
        let (t, f, j) = (self.block(), self.block(), self.block());
        self.branch(c, t, f);
        self.at(t);
        self.sig_assign(target, delay, rhs, span)?;
        if self.live {
            self.jump(j);
        }
        self.at(f);
        let guarded_target = target.lsps.iter().all(|l| match l.root {
            ObjRoot::Decl(d) => matches!(&db.decls[d].kind,
                yavs_sem::decl::DeclKind::Object(o) if o.signal_kind.is_some()),
            _ => false,
        });
        if guarded_target {
            let mode = match delay {
                Delay::Transport => DriveMode::Transport,
                _ => DriveMode::Inertial,
            };
            // `after: None`: the kernel signal's disconnection time (set by elab from the
            // disconnection specification, 0 without one).
            let mut elems = Vec::with_capacity(target.lsps.len());
            self.agg_leaf_names(target.expr, &mut elems);
            if elems.len() != target.lsps.len() {
                return Err(self
                    .cx
                    .unsupported(span, "aggregate targets with choice lists"));
            }
            for (&x, lsp) in elems.iter().zip(&target.lsps) {
                self.disconnect_guarded(lsp, x, mode, span)?;
            }
        }
        self.jump(j);
        self.at(j);
        Ok(())
    }

    /// The target `x` of a guarded assignment (the signal of `lsp`) when its guard is false: each
    /// leaf disconnected at its own disconnection time, a record target leaf by leaf.
    fn disconnect_guarded(&mut self, lsp: &Lsp, x: ExprId, mode: DriveMode, span: Span) -> R<()> {
        let slot = self.driver_of(lsp)?;
        if let Some((d, steps)) = self.comp_steps(x) {
            let path: Vec<u32> = steps
                .iter()
                .filter_map(|s| match *s {
                    crate::expr::Step::Field(n) => Some(n),
                    _ => None,
                })
                .collect();
            if !matches!(self.leaves_under(d, &path).as_slice(), [l] if l.path == path) {
                let covered = self.leaves_under(d, &crate::func::lsp_fields(lsp));
                let p = self.comp_select(d, &steps, span)?;
                for (leaf, sref, _) in &p.leaves {
                    let Some(k) = covered.iter().position(|l| l.path == leaf.path) else {
                        return Err(self.cx.ice(span, "signal target outside its driver"));
                    };
                    self.emit(Inst::Disconnect {
                        driver: slot + k as u32,
                        target: Some(*sref),
                        after: None,
                        mode,
                    });
                }
                return Ok(());
            }
        }
        let (_, sref, _) = self.sig_name(x)?;
        self.emit(Inst::Disconnect {
            driver: slot,
            target: Some(sref),
            after: None,
            mode,
        });
        Ok(())
    }

    /// `GUARD <= condition` (zero delay) in a block's guard process; GUARD is driver slot 0.
    pub fn drive_guard(&mut self, g: yavs_sem::DeclId, cond: ExprId, span: Span) -> R<()> {
        let v = self.scalar_expr(cond)?;
        let tid = self.decl_ty(g, span)?;
        let bias = self.code_bias(tid);
        let code = self.enc(v, bias);
        let wave = self.alloc_n(8 + 32);
        let z = self.int(0);
        self.store(wave, z, Width::B8);
        let va = self.offset(wave, 8);
        self.emit(Inst::LSet {
            base: va,
            idx: z,
            v: code,
        });
        let n = self.int(1);
        let s = self.sig_of(g, span)?;
        self.emit(Inst::Drive {
            driver: 0,
            target: Some(s),
            wave,
            n,
            mode: DriveMode::Inertial,
            reject: None,
        });
        Ok(())
    }

    /// `formal <= e` through driver slot 0, which covers the formal (or its sub-element):
    /// an array value is checked against the formal's descriptor at `dope` in instance data,
    /// a scalar against the range of `formal` (the subtype of `port`), read from `bounds` in
    /// instance data when the range is not static.
    pub fn drive_actual(
        &mut self,
        e: ExprId,
        (formal, port): (Option<yavs_sem::SubtypeId>, yavs_sem::DeclId),
        dope: Option<u32>,
        bounds: Option<u32>,
        span: Span,
    ) -> R<()> {
        let db = self.db;
        let st = db.exprs[e].subtype;
        if ty::has_record(db, db.base(st)) {
            return self.drive_actual_leaves(e, dope, span);
        }
        let tid = self.ty(db.base(st), span)?;
        // A whole formal is named in the check messages; a
        // part of one (individual association) is not.
        let whole = matches!(&db.decls[port].kind,
            yavs_sem::decl::DeclKind::Object(o) if formal == Some(o.subtype));
        let what = if whole {
            format!(
                "port {}",
                db.decls[port].name.to_string().to_ascii_uppercase()
            )
        } else if formal.is_some() && dope.is_none() {
            String::new()
        } else {
            "port actual".to_string()
        };
        let wave = match dope {
            Some(off) => {
                let want = self.addr(Space::Inst, off);
                let val = self.expr(e)?;
                let (data, vd) = self.arr(val, span)?;
                self.check_value_desc(db.base(st), tid, vd, want, &what, span)?;
                let size = self.size_of(tid, want);
                let fifteen = self.int(15);
                let r = self.bin(IntOp::Add, size, fifteen);
                let wave = self.alloc(r);
                let z = self.int(0);
                self.store(wave, z, Width::B8);
                let va = self.offset(wave, 8);
                self.emit(Inst::Copy {
                    dst: va,
                    src: data,
                    bytes: size,
                });
                wave
            }
            None => {
                let logic = yavs_ir::Ty::logic_leaf(self.fb.program().types(), tid).is_some();
                let (_, _, vw) = self.scalar(st, span)?;
                let r = self.scalar_expr(e)?;
                match (formal, bounds) {
                    // Bounds from the instance's generics: `[left, right, dir]` in instance
                    // data, written by the elaborator.
                    (Some(f), Some(off)) => {
                        let rt = self.rt_of(db.base(f));
                        let a = self.addr(Space::Inst, off);
                        let left = self.load(a, Width::B8, rt);
                        let a = self.offset(a, 8);
                        let right = self.load(a, Width::B8, rt);
                        let a = self.offset(a, 8);
                        let dir = self.load(a, Width::B8, RegTy::I64);
                        let rng = crate::expr::Rng {
                            left,
                            right,
                            dir: crate::expr::Dr::Dyn(dir),
                        };
                        self.check_in(r, rng, f, &what);
                    }
                    (Some(f), None) => self.check_scalar(r, Some(st), f, &what, span)?,
                    (None, _) => {}
                }
                let wave = self.alloc_n(8 + 32);
                let z = self.int(0);
                self.store(wave, z, Width::B8);
                let va = self.offset(wave, 8);
                if logic {
                    let bias = self.code_bias(tid);
                    let r = self.enc(r, bias);
                    self.emit(Inst::LSet {
                        base: va,
                        idx: z,
                        v: r,
                    });
                } else {
                    self.store(va, r, vw);
                }
                wave
            }
        };
        let n = self.int(1);
        self.emit(Inst::Drive {
            driver: 0,
            target: None,
            wave,
            n,
            mode: DriveMode::Inertial,
            reject: None,
        });
        Ok(())
    }

    /// `formal <= e` for a formal (or part) with records in its type: leaf `k` of the value
    /// (in leaf order, as the elaborator's `NetGraph::select`) through driver slot `k`.
    fn drive_actual_leaves(&mut self, e: ExprId, dope: Option<u32>, span: Span) -> R<()> {
        let db = self.db;
        let st = db.exprs[e].subtype;
        let t = db.base(st);
        let x = self.expr(e)?;
        let (data, vd) = self.arr(x, span)?;
        if let Some(off) = dope {
            let want = self.addr(Space::Inst, off);
            let tid = self.ty(t, span)?;
            self.check_value_desc(t, tid, vd, want, "port actual", span)?;
        }
        for (k, (path, lst)) in ty::leaves(db, st).into_iter().enumerate() {
            let leaf = crate::RecLeaf {
                path,
                st: lst,
                sig: k as u32,
            };
            let len = self.leaf_count(t, vd, &leaf.path, span)?;
            let size = self.leaf_size(&leaf, len, span)?;
            let fifteen = self.int(15);
            let r = self.bin(IntOp::Add, size, fifteen);
            let wave = self.alloc(r);
            let z = self.int(0);
            self.store(wave, z, Width::B8);
            let va = self.offset(wave, 8);
            self.leaf_of_value(&leaf, &leaf.path, t, (data, vd), (va, len), span)?;
            let n = self.int(1);
            self.emit(Inst::Drive {
                driver: k as u32,
                target: None,
                wave,
                n,
                mode: DriveMode::Inertial,
                reject: None,
            });
        }
        Ok(())
    }

    /// An assert or report statement of a process that `--no-asserts` drops (A54); those of
    /// subprograms run.
    fn dropped_here(&self) -> bool {
        self.kind == yavs_ir::FuncKind::Process && self.cx.drop_asserts
    }

    fn report(
        &mut self,
        msg: Option<ExprId>,
        sev: Option<ExprId>,
        default: i64,
        span: Span,
    ) -> R<()> {
        let (data, dope) = match msg {
            Some(m) => {
                let v = self.expr(m)?;
                self.arr(v, span)?
            }
            None => {
                let st = match self.db.well_known.string {
                    Some(t) => self.db.types[t].first_subtype,
                    None => return Err(self.cx.ice(span, "STRING is not known")),
                };
                let text = b"Assertion violation.";
                let v = yavs_sem::stat::ConstValue::Array(yavs_sem::stat::ArrayConst {
                    bounds: Box::new([(1, Direction::To, text.len() as i64)]),
                    elems: yavs_sem::stat::Elems::Bytes(text.to_vec().into_boxed_slice()),
                });
                let v = self.konst(&v, st, span)?;
                self.arr(v, span)?
            }
        };
        let len = self.dope_len(dope);
        let severity = match sev {
            Some(e) => self.scalar_expr(e)?,
            None => self.int(default),
        };
        self.emit(Inst::Report {
            msg: data,
            len,
            severity,
        });
        Ok(())
    }

    fn var_assign(&mut self, target: &Target, rhs: &Rhs<ExprId>, span: Span) -> R<()> {
        let what = self.target_name(target.expr);
        match rhs {
            Rhs::Simple(e) => self.assign(target.expr, *e, &what, span),
            Rhs::Conditional(alts) => {
                let j = self.block();
                for (k, &(e, c)) in alts.iter().enumerate() {
                    let next = self.block();
                    let mut label = CovArm::Else;
                    if let Some(c) = c {
                        label = CovArm::Cond(self.db.exprs[c].span);
                        let c = self.cond_expr(c)?;
                        let t = self.block();
                        self.branch(c, t, next);
                        self.at(t);
                    }
                    self.cover_branch(self.cur, k as u32, label, Some(self.db.exprs[e].span));
                    self.assign(target.expr, e, &what, span)?;
                    self.jump(j);
                    self.at(next);
                }
                // No final `else`: the arm where no condition holds.
                if alts.last().is_some_and(|a| a.1.is_some()) {
                    self.cover_branch(self.cur, alts.len() as u32, CovArm::Implicit, None);
                }
                self.jump(j);
                self.at(j);
                Ok(())
            }
            Rhs::Selected {
                expr,
                matching,
                alts,
            } => {
                let sets: Vec<&ChoiceSet> = alts.iter().map(|a| &a.1).collect();
                let blocks = self.case_blocks(*expr, *matching, &sets, span)?;
                let j = self.block();
                for (k, (&(e, ref set), b)) in alts.iter().zip(blocks).enumerate() {
                    self.at(b);
                    let label = self.choice_arm(set);
                    self.cover_branch(self.cur, k as u32, label, Some(self.db.exprs[e].span));
                    self.assign(target.expr, e, &what, span)?;
                    self.jump(j);
                }
                self.at(j);
                Ok(())
            }
        }
    }

    fn assign(&mut self, target: ExprId, e: ExprId, what: &str, span: Span) -> R<()> {
        let x = &self.db.exprs[target];
        if !matches!(x.kind, ExprKind::Aggregate { .. }) {
            // A composite target with an index or slice in its name is evaluated and checked
            // before the value, any other after it (the reference simulators agree on the
            // first only, #1156, lrm-checks L187).
            let first = matches!(
                self.db.types[self.db.base(x.subtype)].kind,
                TypeKind::Array { .. } | TypeKind::Record { .. }
            ) && self.indexed(target);
            let (p, v) = if let ExprKind::Slice { prefix, range } = &x.kind
                && first
                && !self.is_general(self.db.base(self.db.exprs[*prefix].subtype), span)?
            {
                let s = self.slice_checked(*prefix, range, span)?;
                let v = self.with_target_dope(target, Some(s.nd), |fx| fx.value_expr(e))?;
                (self.slice_place(s, span)?, v)
            } else if first {
                let p: Place = self.place(target)?;
                let dope = match p {
                    Place::Array { dope, .. } => Some(dope),
                    _ => None,
                };
                (
                    p,
                    self.with_target_dope(target, dope, |fx| fx.value_expr(e))?,
                )
            } else {
                let v = self.value_expr(e)?;
                (self.place(target)?, v)
            };
            return self.store_place(p, v, self.db.exprs[e].subtype, what, span);
        }
        let v = self.value_expr(e)?;
        let t = self.db.base(self.db.exprs[e].subtype);
        // The value may be one of the target variables (`(r.b, r.a) := r`, #815): copy it
        // whole before the first element is written.
        let fresh = matches!(
            self.db.exprs[e].kind,
            ExprKind::Aggregate { .. } | ExprKind::Call { .. }
        );
        let v = match v {
            crate::expr::V::A(data, desc) if !fresh => {
                let tid = self.ty(t, span)?;
                let size = self.size_of(tid, desc);
                let dst = self.alloc_val(size, tid, Some(desc));
                self.emit(Inst::Copy {
                    dst,
                    src: data,
                    bytes: size,
                });
                crate::expr::V::A(dst, desc)
            }
            s => s,
        };
        self.assign_aggregate(target, v, t, span)
    }

    /// Whether the name `e` has an index or a slice (through fields and dereferences).
    fn indexed(&self, e: ExprId) -> bool {
        match &self.db.exprs[e].kind {
            ExprKind::Index { .. } | ExprKind::Slice { .. } => true,
            ExprKind::Field { prefix, .. } | ExprKind::Deref { prefix } => self.indexed(*prefix),
            _ => false,
        }
    }

    /// `(a, b) := v` (LRM 10.6.2.1): each element of the aggregate target `agg` gets the
    /// matching element of the value `v` of type `t` (#350: records, nested aggregates and
    /// matrices through `walk_agg`).
    fn assign_aggregate(&mut self, agg: ExprId, v: crate::expr::V, t: TypeId, span: Span) -> R<()> {
        self.walk_agg(agg, t, &[v], span, &mut |fx, hit, subs, st| match hit {
            Hit::Flat(a, t) => fx.assign_flat(a, subs[0], t, span),
            Hit::Leaf(x) => {
                let what = fx.target_name(x);
                let p = fx.place(x)?;
                fx.store_place(p, subs[0], st, &what, span)
            }
        })
    }

    /// An aggregate target `agg` of a one-dimensional array of scalars: each element gets the
    /// matching element of the value, positionally or by index choice, a 2008 piece a slice.
    fn assign_flat(&mut self, agg: ExprId, v: crate::expr::V, t: TypeId, span: Span) -> R<()> {
        let db = self.db;
        let ExprKind::Aggregate { assocs, .. } = &db.exprs[agg].kind else {
            return Err(self.cx.ice(span, "aggregate target is not an aggregate"));
        };
        let Some((elem, 1)) = ty::array_of(db, t) else {
            return Err(self.cx.ice(span, "flat aggregate target of a non-array"));
        };
        let (data, dope) = self.arr(v, span)?;
        let tid = self.ty(t, span)?;
        let logic = yavs_ir::Ty::logic_leaf(self.fb.program().types(), tid).is_some();
        let bias = self.code_bias(tid);
        let (_, rt, w) = self.elem_scalar(elem, span)?;
        let count = self.dope_len(dope);
        let named = self.named_target_positions(assocs, t, 0, span)?;
        // The position of the next positional element; a 2008 slice piece takes as many
        // elements as its target has, from there.
        // The aggregate must cover the value exactly (LRM 10.6.2.1), checked first.
        if let Some(want) = self.cover_dope(assocs, named.as_deref(), false, span)? {
            let what = self.msg("target", Dir::To);
            self.emit(Inst::SubtypeCheck {
                dope,
                want,
                dims: 1,
                what,
            });
        }
        let mut k = self.int(0);
        for (i, a) in assocs.iter().enumerate() {
            if a.slice_piece {
                let what = self.target_name(a.value);
                let p = self.place(a.value)?;
                let Place::Array { dope: pd, .. } = p else {
                    return Err(self.cx.ice(span, "slice piece of a scalar target"));
                };
                if let Some(ps) = &named {
                    k = self.named_piece(ps[i], pd);
                }
                let len = self.dope_len(pd);
                let size = self.size_of(tid, pd);
                let src = if logic {
                    // Planes hold the leftmost element last.
                    let piece = self.alloc(size);
                    let r = self.bin(IntOp::Sub, count, k);
                    let src_off = self.bin(IntOp::Sub, r, len);
                    let z = self.int(0);
                    self.emit(Inst::LCopy {
                        dst: piece,
                        dst_off: z,
                        src: data,
                        src_off,
                        n: len,
                    });
                    piece
                } else {
                    let a = self.reg(RegTy::Ptr);
                    self.emit(Inst::Index {
                        dst: a,
                        base: data,
                        pos: k,
                        stride: w.bytes(),
                    });
                    a
                };
                let st = db.exprs[a.value].subtype;
                self.store_place(p, crate::expr::V::A(src, pd), st, &what, span)?;
                k = self.bin(IntOp::Add, k, len);
                continue;
            }
            let pos = match a.choices.first() {
                None => {
                    let pos = k;
                    let one = self.int(1);
                    k = self.bin(IntOp::Add, k, one);
                    pos
                }
                Some(Choice::Expr(_)) if let Some(ps) = &named => self.int(ps[i].0),
                Some(&Choice::Expr(c)) => {
                    self.lone_choice(c, t, &[dope], span)?;
                    self.int(0)
                }
                _ => return Err(self.cx.ice(span, "unmapped aggregate target choice")),
            };
            let x = if logic {
                let one = self.int(1);
                let last = self.bin(IntOp::Sub, count, one);
                let idx = self.bin(IntOp::Sub, last, pos);
                let c = self.reg(RegTy::I64);
                self.emit(Inst::LGet {
                    dst: c,
                    base: data,
                    idx,
                });
                self.dec(c, bias)
            } else {
                let a = self.reg(RegTy::Ptr);
                self.emit(Inst::Index {
                    dst: a,
                    base: data,
                    pos,
                    stride: w.bytes(),
                });
                self.load(a, w, rt)
            };
            let what = self.target_name(a.value);
            let p = self.place(a.value)?;
            self.store_place(p, crate::expr::V::S(x), elem, &what, span)?;
        }
        Ok(())
    }

    /// Walk the aggregate target `agg` against the values `vals` (one per waveform element for
    /// a signal target) of type `t` (LRM 10.5.2.1, 10.6.2.1, #350): a record value hands each
    /// element its field, positionally or by field name; an array of composites each element
    /// its element; a matrix each (sub-)aggregate its row, down to the scalar elements. A
    /// target element that is an aggregate is walked with its sub-values; the others, and the
    /// aggregates of one-dimensional arrays of scalars, go to `cb`.
    fn walk_agg(
        &mut self,
        agg: ExprId,
        t: TypeId,
        vals: &[crate::expr::V],
        span: Span,
        cb: HitFn<Self>,
    ) -> R<()> {
        let db = self.db;
        let ExprKind::Aggregate { assocs, .. } = &db.exprs[agg].kind else {
            return Err(self.cx.ice(span, "aggregate target is not an aggregate"));
        };
        if matches!(db.types[t].kind, TypeKind::Record { .. }) {
            let tid = self.ty(t, span)?;
            for (i, a) in assocs.iter().enumerate() {
                let n = match &a.choices[..] {
                    [] => i as u32,
                    [Choice::Element(n)] => *n,
                    _ => return Err(self.cx.ice(span, "unmapped record aggregate target choice")),
                };
                let st = self.field_subtype(t, n)?;
                let mut subs = Vec::with_capacity(vals.len());
                for &v in vals {
                    let (data, desc) = self.arr(v, span)?;
                    let (addr, d) = self.field_addr(tid, data, desc, n, span)?;
                    subs.push(self.value_at(st, addr, d, span)?);
                }
                self.walk_elem(a.value, st, &subs, span, cb)?;
            }
            return Ok(());
        }
        let Some((elem, dims)) = ty::array_of(db, t) else {
            return Err(self.cx.unsupported(span, "aggregate targets of this type"));
        };
        let general = self.is_general(t, span)?;
        if dims == 1 && !general {
            return cb(self, Hit::Flat(agg, t), vals, elem);
        }
        if dims > 1 {
            return self.walk_matrix(agg, t, elem, vals, span, cb);
        }
        let ttid = self.ty(t, span)?;
        if general && self.is_logic(ttid) {
            return self.walk_logic_rows(assocs, t, ttid, elem, vals, span, cb);
        }
        // An array of composites: element `pos` of each value is the sub-value.
        let tid = ttid;
        let named = self.named_target_positions(assocs, t, 0, span)?;
        let mut parts = Vec::with_capacity(vals.len());
        for &v in vals {
            parts.push(self.arr(v, span)?);
        }
        // The aggregate must cover every value exactly, checked first.
        if let Some(want) = self.composite_cover(assocs, named.as_deref(), span)? {
            for &(_, dope) in &parts {
                let what = self.msg("target", Dir::To);
                self.emit(Inst::SubtypeCheck {
                    dope,
                    want,
                    dims: 1,
                    what,
                });
            }
        }
        let mut k = self.int(0);
        for (i, a) in assocs.iter().enumerate() {
            let piece = if a.slice_piece {
                Some(self.dope_of(a.value)?)
            } else {
                None
            };
            let pos = match (piece, a.choices.first()) {
                (Some(pd), _) if let Some(ps) = &named => self.named_piece(ps[i], pd),
                (_, None) | (Some(_), _) => k,
                (None, Some(Choice::Expr(_))) if let Some(ps) = &named => self.int(ps[i].0),
                (None, Some(&Choice::Expr(c))) => {
                    let dopes: Vec<Reg> = parts.iter().map(|p| p.1).collect();
                    self.lone_choice(c, t, &dopes, span)?;
                    self.int(0)
                }
                _ => return Err(self.cx.ice(span, "unmapped aggregate target choice")),
            };
            let mut subs = Vec::with_capacity(vals.len());
            for &(data, dope) in &parts {
                let (etid, ed) = self.elem_desc(tid, dope)?;
                let addr = self.elem_addr(tid, data, dope, pos);
                subs.push(match piece {
                    Some(pd) => {
                        // A piece is read with its target's bounds: the elements must match.
                        if Ty::needs_desc(self.fb.program().types(), etid) {
                            let (_, pe) = self.elem_desc(tid, pd)?;
                            self.check_value_desc(db.base(elem), etid, ed, pe, "target", span)?;
                        }
                        crate::expr::V::A(addr, pd)
                    }
                    None => self.elem_value_at(elem, addr, ed, span)?,
                });
            }
            let rows = match piece {
                Some(pd) => self.dope_len(pd),
                None => self.int(1),
            };
            if piece.is_some() {
                cb(self, Hit::Leaf(a.value), &subs, db.exprs[a.value].subtype)?;
            } else {
                self.walk_elem(a.value, elem, &subs, span, cb)?;
            }
            k = self.bin(IntOp::Add, pos, rows);
        }
        Ok(())
    }

    /// The bounds `0 to n - 1` an aggregate target of an array of composites covers, 2008 pieces
    /// counted by the bounds of their target names (signal or variable).
    fn composite_cover(
        &mut self,
        assocs: &[yavs_sem::hir::AggAssoc],
        named: Option<&[(i64, i64)]>,
        span: Span,
    ) -> R<Option<Reg>> {
        if named.is_some() || !assocs.iter().any(|a| a.slice_piece) {
            return self.cover_dope(assocs, named, false, span);
        }
        let mut n = self.int(0);
        for a in assocs {
            let len = if a.slice_piece {
                let d = self.dope_of(a.value)?;
                self.dope_len(d)
            } else {
                self.int(1)
            };
            n = self.bin(IntOp::Add, n, len);
        }
        let (z, one) = (self.int(0), self.int(1));
        let last = self.bin(IntOp::Sub, n, one);
        Ok(Some(self.one_dope(z, last, z)))
    }

    /// An aggregate target of an array of logic arrays (#618): the rows of a value are bit
    /// planes, so each target element gets a copy of its row, a 2008 piece of its rows.
    #[allow(clippy::too_many_arguments)]
    fn walk_logic_rows(
        &mut self,
        assocs: &[yavs_sem::hir::AggAssoc],
        t: TypeId,
        tid: yavs_ir::TyId,
        elem: yavs_sem::SubtypeId,
        vals: &[crate::expr::V],
        span: Span,
        cb: HitFn<Self>,
    ) -> R<()> {
        let db = self.db;
        let named = self.named_target_positions(assocs, t, 0, span)?;
        let mut parts = Vec::with_capacity(vals.len());
        for &v in vals {
            let (data, dope) = self.arr(v, span)?;
            let (etid, ed) = self.elem_desc(tid, dope)?;
            let count = self.layout_count(tid, dope);
            let row = self.layout_count(etid, ed);
            parts.push((data, dope, etid, ed, count, row));
        }
        // The aggregate must cover every value exactly, checked first.
        let want = self.composite_cover(assocs, named.as_deref(), span)?;
        if let Some(want) = want {
            for &(_, dope, ..) in &parts {
                let what = self.msg("target", Dir::To);
                self.emit(Inst::SubtypeCheck {
                    dope,
                    want,
                    dims: 1,
                    what,
                });
            }
        }
        let mut k = self.int(0);
        for (i, a) in assocs.iter().enumerate() {
            let piece = if a.slice_piece {
                Some(self.dope_of(a.value)?)
            } else {
                None
            };
            let pos = match (piece, a.choices.first()) {
                (Some(pd), _) if let Some(ps) = &named => self.named_piece(ps[i], pd),
                (_, None) | (Some(_), _) => k,
                (None, Some(Choice::Expr(_))) if let Some(ps) = &named => self.int(ps[i].0),
                (None, Some(&Choice::Expr(c))) => {
                    let dopes: Vec<Reg> = parts.iter().map(|p| p.1).collect();
                    self.lone_choice(c, t, &dopes, span)?;
                    self.int(0)
                }
                _ => return Err(self.cx.ice(span, "unmapped aggregate target choice")),
            };
            let rows = match piece {
                Some(pd) => self.dope_len(pd),
                None => self.int(1),
            };
            let mut subs = Vec::with_capacity(parts.len());
            for &(data, _, etid, ed, count, row) in &parts {
                let (size, desc) = match piece {
                    Some(pd) => {
                        // A piece has its target's bounds: the rows must have its row length.
                        let (_, pe) = self.elem_desc(tid, pd)?;
                        let what = self.msg("target", Dir::To);
                        self.emit(Inst::SubtypeCheck {
                            dope: ed,
                            want: pe,
                            dims: 1,
                            what,
                        });
                        (self.size_of(tid, pd), pd)
                    }
                    None => (self.size_of(etid, ed), ed),
                };
                let buf = self.alloc(size);
                // Planes hold the leftmost element last.
                let end = self.bin(IntOp::Add, pos, rows);
                let before = self.bin(IntOp::Mul, end, row);
                let src_off = self.bin(IntOp::Sub, count, before);
                let n = self.bin(IntOp::Mul, rows, row);
                let z = self.int(0);
                self.emit(Inst::LCopy {
                    dst: buf,
                    dst_off: z,
                    src: data,
                    src_off,
                    n,
                });
                subs.push(crate::expr::V::A(buf, desc));
            }
            if piece.is_some() {
                cb(self, Hit::Leaf(a.value), &subs, db.exprs[a.value].subtype)?;
            } else {
                self.walk_elem(a.value, elem, &subs, span, cb)?;
            }
            k = self.bin(IntOp::Add, pos, rows);
        }
        Ok(())
    }

    /// One element of an aggregate target: walked on when it is an aggregate itself, else a
    /// leaf for `cb`.
    fn walk_elem(
        &mut self,
        x: ExprId,
        st: yavs_sem::SubtypeId,
        subs: &[crate::expr::V],
        span: Span,
        cb: HitFn<Self>,
    ) -> R<()> {
        if let ExprKind::Aggregate { .. } = &self.db.exprs[x].kind {
            let t = self.db.base(st);
            return self.walk_agg(x, t, subs, span, cb);
        }
        cb(self, Hit::Leaf(x), subs, st)
    }

    /// A matrix target (a multi-dimensional array of scalars): the aggregate of dimension `d`
    /// holds the aggregates of dimension `d + 1`, the last one the scalar elements (LRM
    /// 9.3.3.3). Positions are static (positional or constant choices). A composite element is
    /// walked on, or handed to `cb` by reference; a logic array element as a copy of its row.
    fn walk_matrix(
        &mut self,
        agg: ExprId,
        t: TypeId,
        elem: yavs_sem::SubtypeId,
        vals: &[crate::expr::V],
        span: Span,
        cb: HitFn<Self>,
    ) -> R<()> {
        let db = self.db;
        let tid = self.ty(t, span)?;
        let general = self.is_general(t, span)?;
        let logic = self.is_logic(tid);
        let bias = self.code_bias(tid);
        let ndims = ty::array_of(db, t).map_or(0, |x| x.1);
        let mut parts = Vec::with_capacity(vals.len());
        for &v in vals {
            let (data, dope) = self.arr(v, span)?;
            let count = self.layout_count(tid, dope);
            let lens: Vec<Reg> = (0..ndims)
                .map(|k| {
                    let dst = self.reg(RegTy::I64);
                    self.emit(Inst::DopeLen { dst, dope, dim: k });
                    dst
                })
                .collect();
            parts.push((data, dope, count, lens));
        }
        // Every dimension must be covered exactly (LRM 10.6.2.1), checked first.
        let mut sizes = Vec::new();
        self.matrix_sizes(agg, 0, ndims, t, &mut sizes, span)?;
        let want = self.alloc_n(24 * u32::from(ndims));
        let z = self.int(0);
        for (k, &n) in sizes.iter().enumerate() {
            let at = self.offset(want, 24 * k as u32);
            let last = self.int(n - 1);
            let parts_ = self.fb.regs(&[z, last, z]);
            self.emit(Inst::MakeDope { at, parts: parts_ });
        }
        for &(_, dope, _, _) in &parts {
            let what = self.msg("target", Dir::To);
            self.emit(Inst::SubtypeCheck {
                dope,
                want,
                dims: ndims,
                what,
            });
        }
        let mut path = Vec::new();
        let mut leaf = |fx: &mut Self, x: ExprId, path: &[i64]| -> R<()> {
            let mut subs = Vec::with_capacity(parts.len());
            for (data, dope, count, lens) in &parts {
                let mut flat = fx.int(path[0]);
                for (k, &p) in path.iter().enumerate().skip(1) {
                    let m = fx.bin(IntOp::Mul, flat, lens[k]);
                    let pk = fx.int(p);
                    flat = fx.bin(IntOp::Add, m, pk);
                }
                subs.push(if general && logic {
                    let (etid, ed) = fx.elem_desc(tid, *dope)?;
                    let row = fx.layout_count(etid, ed);
                    let size = fx.size_of(etid, ed);
                    let buf = fx.alloc(size);
                    // Planes hold the leftmost element last.
                    let one = fx.int(1);
                    let end = fx.bin(IntOp::Add, flat, one);
                    let before = fx.bin(IntOp::Mul, end, row);
                    let src_off = fx.bin(IntOp::Sub, *count, before);
                    let z = fx.int(0);
                    fx.emit(Inst::LCopy {
                        dst: buf,
                        dst_off: z,
                        src: *data,
                        src_off,
                        n: row,
                    });
                    crate::expr::V::A(buf, ed)
                } else if general {
                    let (_, ed) = fx.elem_desc(tid, *dope)?;
                    let addr = fx.elem_addr(tid, *data, *dope, flat);
                    fx.elem_value_at(elem, addr, ed, span)?
                } else {
                    let (_, rt, w) = fx.elem_scalar(elem, span)?;
                    crate::expr::V::S(if logic {
                        let code = fx.elem_at(*data, flat, *count, true, w);
                        fx.dec(code, bias)
                    } else {
                        let a = fx.reg(RegTy::Ptr);
                        fx.emit(Inst::Index {
                            dst: a,
                            base: *data,
                            pos: flat,
                            stride: w.bytes(),
                        });
                        fx.load(a, w, rt)
                    })
                });
            }
            fx.walk_elem(x, elem, &subs, span, &mut *cb)
        };
        self.matrix_level(agg, 0, ndims, t, &mut path, &mut leaf, span)
    }

    /// The number of elements the first branch of matrix target `agg` covers in each
    /// dimension from `depth` on.
    fn matrix_sizes(
        &mut self,
        agg: ExprId,
        depth: u8,
        ndims: u8,
        t: TypeId,
        out: &mut Vec<i64>,
        span: Span,
    ) -> R<()> {
        let ExprKind::Aggregate { assocs, .. } = &self.db.exprs[agg].kind else {
            return Err(self.cx.ice(span, "matrix target level is not an aggregate"));
        };
        let named = self.named_target_positions(assocs, t, usize::from(depth), span)?;
        let n = match &named {
            Some(ps) => ps.iter().map(|&(p, l)| p + l).max().unwrap_or(0),
            None => assocs.len() as i64,
        };
        out.push(n);
        if depth + 1 < ndims
            && let Some(a) = assocs.first()
        {
            self.matrix_sizes(a.value, depth + 1, ndims, t, out, span)?;
        }
        Ok(())
    }

    /// The associations of one dimension of a matrix target, in order, with their positions.
    #[allow(clippy::too_many_arguments)]
    fn matrix_level(
        &mut self,
        agg: ExprId,
        depth: u8,
        ndims: u8,
        t: TypeId,
        path: &mut Vec<i64>,
        leaf: LeafFn<Self>,
        span: Span,
    ) -> R<()> {
        let db = self.db;
        let ExprKind::Aggregate { assocs, .. } = &db.exprs[agg].kind else {
            return Err(self.cx.ice(span, "matrix target level is not an aggregate"));
        };
        let named = self.named_target_positions(assocs, t, usize::from(depth), span)?;
        if named.is_none() && assocs.iter().any(|a| !a.choices.is_empty()) {
            return Err(self
                .cx
                .unsupported(span, "non-static choices in matrix aggregate targets"));
        }
        for (i, a) in assocs.iter().enumerate() {
            if a.slice_piece || a.choices.len() > 1 {
                return Err(self
                    .cx
                    .unsupported(span, "pieces in matrix aggregate targets"));
            }
            path.push(named.as_ref().map_or(i as i64, |ps| ps[i].0));
            if depth + 1 < ndims {
                self.matrix_level(a.value, depth + 1, ndims, t, path, leaf, span)?;
            } else {
                leaf(self, a.value, path)?;
            }
            path.pop();
        }
        Ok(())
    }

    /// Value positions of the associations of a named aggregate target, and each one's choice
    /// length (#244, #264, user, 2026-10-19, lrm-checks L68): the aggregate runs from its
    /// lowest to its highest choice in the direction of its first range choice, else of the
    /// index subtype of its type `t` (LRM 9.3.3.3); its leftmost index takes the value's
    /// leftmost element, and a piece takes the elements of its range in the aggregate's order.
    /// `None` for a positional target and for one whose only choice is a non-static element
    /// choice (`lone_choice`). `dim` is the dimension (of a matrix) the associations index.
    fn named_target_positions(
        &mut self,
        assocs: &[yavs_sem::hir::AggAssoc],
        t: TypeId,
        dim: usize,
        span: Span,
    ) -> R<Option<Vec<(i64, i64)>>> {
        use yavs_sem::expr::aggregate::{StaticRange, range_value, subtype_range};
        let db = self.db;
        if assocs.iter().any(|a| a.choices.is_empty()) {
            return Ok(None);
        }
        if let [a] = assocs
            && let [Choice::Expr(e)] = &a.choices[..]
            && db
                .value(*e)
                .and_then(yavs_sem::stat::ConstValue::as_int)
                .is_none()
        {
            return Ok(None);
        }
        let first = assocs
            .iter()
            .flat_map(|a| a.choices.iter())
            .find_map(|c| match c {
                Choice::Range(rc) => Some(rc),
                _ => None,
            });
        let mut rs = Vec::with_capacity(assocs.len());
        for a in assocs {
            let r = match &a.choices[..] {
                [Choice::Range(rc)] => range_value(db, rc),
                [Choice::Expr(e)] => db
                    .value(*e)
                    .and_then(yavs_sem::stat::ConstValue::as_int)
                    .map(|i| StaticRange::new(i, Direction::To, i)),
                _ => None,
            };
            let Some(r) = r else {
                return Err(self
                    .cx
                    .unsupported(span, "aggregate targets with several or non-static choices"));
            };
            rs.push(r);
        }
        let dir = match first {
            Some(rc) => range_value(db, rc).map(|r| r.dir),
            None => match &db.types[t].kind {
                TypeKind::Array { indexes, .. } => {
                    subtype_range(db, indexes[dim], 0).map(|r| r.dir)
                }
                _ => None,
            },
        };
        let Some(dir) = dir else {
            return Err(self
                .cx
                .ice(span, "unresolved direction of an aggregate target"));
        };
        let live = rs.iter().filter(|r| !r.is_null());
        let (Some(low), Some(high)) = (
            live.clone().map(|r| r.low()).min(),
            live.map(|r| r.high()).max(),
        ) else {
            // Only null choices: nothing is assigned.
            return Ok(Some(rs.iter().map(|_| (0, 0)).collect()));
        };
        let len = |r: &StaticRange| i64::try_from(r.len()).unwrap_or(i64::MAX);
        Ok(Some(
            rs.iter()
                .map(|r| match dir {
                    _ if r.is_null() => (0, 0),
                    Direction::To => (r.low() - low, len(r)),
                    Direction::Downto => (high - r.high(), len(r)),
                })
                .collect(),
        ))
    }

    /// The lone non-static element choice `c` of an aggregate target of type `t` (LRM 9.3.3.3
    /// allows no other choice with it): checked against the index subtype, then each value
    /// (descriptors `dopes`) must have exactly one element, which the choice's target takes.
    fn lone_choice(&mut self, c: ExprId, t: TypeId, dopes: &[Reg], span: Span) -> R<()> {
        let db = self.db;
        let TypeKind::Array { indexes, .. } = &db.types[t].kind else {
            return Err(self.cx.ice(span, "aggregate target of a non-array type"));
        };
        let i = self.scalar_expr(c)?;
        self.check_scalar(i, Some(db.exprs[c].subtype), indexes[0], "index", span)?;
        let z = self.int(0);
        let want = self.one_dope(i, i, z);
        let what = self.msg("target", Dir::To);
        for &dope in dopes {
            self.emit(Inst::SubtypeCheck {
                dope,
                want,
                dims: 1,
                what,
            });
        }
        Ok(())
    }

    /// The start of a named piece (`pos`, choice length) of an aggregate target, after
    /// checking that its choice has as many elements as the piece `pd`.
    fn named_piece(&mut self, (pos, len): (i64, i64), pd: Reg) -> Reg {
        let (z, one) = (self.int(0), self.int(1));
        let n = self.int(len);
        let last = self.bin(IntOp::Sub, n, one);
        let dope = self.one_dope(z, last, z);
        let what = self.msg("target", Dir::To);
        self.emit(Inst::SubtypeCheck {
            dope,
            want: pd,
            dims: 1,
            what,
        });
        self.int(pos)
    }

    /// A descriptor `0 to n - 1` for the `n` elements an aggregate target covers: from its
    /// choices' positions `named`, else positionally (`pieces_dope`); `None` for a lone
    /// non-static choice, which `lone_choice` checks.
    fn cover_dope(
        &mut self,
        assocs: &[yavs_sem::hir::AggAssoc],
        named: Option<&[(i64, i64)]>,
        signal: bool,
        span: Span,
    ) -> R<Option<Reg>> {
        if let Some(ps) = named {
            let n = ps.iter().map(|&(p, l)| p + l).max().unwrap_or(0);
            let (z, last) = (self.int(0), self.int(n - 1));
            return Ok(Some(self.one_dope(z, last, z)));
        }
        if assocs.iter().any(|a| !a.choices.is_empty()) {
            return Ok(None);
        }
        self.pieces_dope(assocs, signal, span).map(Some)
    }

    /// A descriptor `0 to n - 1` for the `n` elements a positional aggregate target covers
    /// (`signal`: its elements are signal names).
    fn pieces_dope(
        &mut self,
        assocs: &[yavs_sem::hir::AggAssoc],
        signal: bool,
        span: Span,
    ) -> R<Reg> {
        let mut n = self.int(0);
        for a in assocs {
            let len = if !a.slice_piece {
                self.int(1)
            } else if signal {
                match self.sig_name(a.value)?.2 {
                    Some(d) => self.dope_len(d),
                    None => return Err(self.cx.ice(span, "slice piece of a scalar signal")),
                }
            } else {
                match self.place(a.value)? {
                    Place::Array { dope, .. } => self.dope_len(dope),
                    _ => return Err(self.cx.ice(span, "slice piece of a scalar target")),
                }
            };
            n = self.bin(IntOp::Add, n, len);
        }
        let (z, one) = (self.int(0), self.int(1));
        let last = self.bin(IntOp::Sub, n, one);
        Ok(self.one_dope(z, last, z))
    }

    pub(crate) fn target_name(&self, e: ExprId) -> String {
        let mut e = e;
        loop {
            match &self.db.exprs[e].kind {
                ExprKind::Obj(d) => return ty::obj_desc(self.db, *d),
                ExprKind::Index { prefix, .. } | ExprKind::Slice { prefix, .. } => e = *prefix,
                _ => return "target".into(),
            }
        }
    }

    fn sig_assign(
        &mut self,
        target: &Target,
        delay: &Delay,
        rhs: &Rhs<Waveform>,
        span: Span,
    ) -> R<()> {
        match rhs {
            Rhs::Simple(w) => self.drive(target, delay, w, span),
            Rhs::Conditional(alts) => {
                let j = self.block();
                for (k, (w, c)) in alts.iter().enumerate() {
                    let next = self.block();
                    let mut label = CovArm::Else;
                    if let Some(c) = c {
                        label = CovArm::Cond(self.db.exprs[*c].span);
                        let c = self.cond_expr(*c)?;
                        let t = self.block();
                        self.branch(c, t, next);
                        self.at(t);
                    }
                    let pos = self.wave_pos(w);
                    self.cover_branch(self.cur, k as u32, label, pos);
                    self.drive(target, delay, w, span)?;
                    self.jump(j);
                    self.at(next);
                }
                // No final `else`: the arm where no condition holds.
                if alts.last().is_some_and(|a| a.1.is_some()) {
                    self.cover_branch(self.cur, alts.len() as u32, CovArm::Implicit, None);
                }
                self.jump(j);
                self.at(j);
                Ok(())
            }
            Rhs::Selected {
                expr,
                matching,
                alts,
            } => {
                let sets: Vec<&ChoiceSet> = alts.iter().map(|a| &a.1).collect();
                let blocks = self.case_blocks(*expr, *matching, &sets, span)?;
                let j = self.block();
                for (k, ((w, set), b)) in alts.iter().zip(blocks).enumerate() {
                    self.at(b);
                    let label = self.choice_arm(set);
                    let pos = self.wave_pos(w);
                    self.cover_branch(self.cur, k as u32, label, pos);
                    self.drive(target, delay, w, span)?;
                    self.jump(j);
                }
                self.at(j);
                Ok(())
            }
        }
    }

    /// The instance signal and driver slot of a whole-signal target.
    /// The driver slot of a target's longest static prefix: the `ProcessInfo::drivers` entry
    /// with the same root and path (slots are 1:1 with those entries, as yavs-elab expects).
    pub(crate) fn driver_of(&mut self, lsp: &Lsp) -> R<u32> {
        match self.driver_index(lsp) {
            Some(k) => Ok(self.driver_base.get(k).copied().unwrap_or(k as u32)),
            None => Err(self
                .cx
                .ice(lsp.span, "signal target without a driver of the process")),
        }
    }

    /// The `ProcessInfo::drivers` entry through which `lsp` is driven.
    pub(crate) fn driver_index(&self, lsp: &Lsp) -> Option<usize> {
        let key = format!("{:?}{:?}", lsp.root, lsp.path);
        let exact = self
            .drivers
            .iter()
            .position(|l| format!("{:?}{:?}", l.root, l.path) == key);
        // A target in a subprogram declared in the process whose index reads a parameter is
        // driven through the shorter prefix sem stored (lsp.rs, #205).
        let prefix = || {
            self.drivers.iter().position(|l| {
                l.root == lsp.root
                    && l.path.len() < lsp.path.len()
                    && format!("{:?}", l.path) == format!("{:?}", &lsp.path[..l.path.len()])
            })
        };
        // The same prefix written again (`s(1) <= ..` twice): sem kept the first one.
        let same = || self.drivers.iter().position(|l| self.db.same_lsp(l, lsp));
        exact.or_else(same).or_else(prefix)
    }

    /// The leaf table of target `target` (selections `steps` of record signal `d`) and the first
    /// driver slot of its leaves, when `SigScatter` drives all of it: a record or an array of
    /// records of a shape the table takes, and its leaves are consecutive among the `covered` ones
    /// of the driver that starts at slot `drv`.
    fn scatter_table(
        &mut self,
        d: yavs_sem::DeclId,
        steps: &[crate::expr::Step<'_>],
        drv: u32,
        covered: &[crate::RecLeaf],
        target: ExprId,
        span: Span,
    ) -> R<Option<(yavs_ir::ConstId, u32)>> {
        use crate::expr::Step;
        let fi = |s: &[Step<'_>]| {
            s.iter()
                .all(|s| matches!(s, Step::Field(_) | Step::Index(_)))
        };
        let ok = match steps.split_last() {
            Some((Step::Slice(_), rest)) => fi(rest),
            _ => fi(steps),
        };
        if !ok {
            return Ok(None);
        }
        let path: Vec<u32> = steps
            .iter()
            .filter_map(|s| match *s {
                Step::Field(n) => Some(n),
                _ => None,
            })
            .collect();
        let all = self.leaves_under(d, &path);
        let Some(first) = all.first() else {
            return Ok(None);
        };
        let Some(pos) = covered.iter().position(|l| l.path == first.path) else {
            return Ok(None);
        };
        let same = covered
            .get(pos..pos + all.len())
            .is_some_and(|c| c.iter().zip(&all).all(|(a, b)| a.path == b.path));
        if !same {
            return Ok(None);
        }
        let tid = self.ty(self.db.base(self.db.exprs[target].subtype), span)?;
        if !self.part_value_ok(steps, tid) {
            return Ok(None);
        }
        Ok(self
            .table_for(d, &path, tid, span)?
            .map(|t| (t, drv + pos as u32)))
    }

    /// A composite signal part with records (or several leaves) as a target: each leaf is
    /// driven with its elements of every waveform value, through its own driver slot.
    #[allow(clippy::too_many_arguments)]
    fn drive_record(
        &mut self,
        d: yavs_sem::DeclId,
        steps: &[crate::expr::Step<'_>],
        base: Result<u32, Reg>,
        covered: &[crate::RecLeaf],
        target: &Target,
        delay: &Delay,
        elems: &[yavs_sem::hir::WaveElem],
        span: Span,
    ) -> R<()> {
        if elems.iter().any(|e| e.value.is_none()) {
            // The target is evaluated once for all elements (#1157).
            let p = self.comp_select(d, steps, span)?;
            return self.drive_nulls(
                elems,
                delay,
                span,
                |fx, one, dl| fx.drive_record_part(&p, None, base, covered, target, dl, one, span),
                |fx, after, mode| fx.disconnect_leaves(&p, base, covered, after, mode, span),
            );
        }
        let (whole, p) =
            self.target_part(d, steps, base, covered, elems.len(), target.expr, span)?;
        self.drive_record_part(&p, whole, base, covered, target, delay, elems, span)
    }

    /// [`Fx::drive_record`] of the part `p`, through one `SigScatter` when `whole` is given.
    #[allow(clippy::too_many_arguments)]
    fn drive_record_part(
        &mut self,
        p: &crate::expr::SigPart,
        whole: Option<(yavs_ir::ConstId, u32)>,
        base: Result<u32, Reg>,
        covered: &[crate::RecLeaf],
        target: &Target,
        delay: &Delay,
        elems: &[yavs_sem::hir::WaveElem],
        span: Span,
    ) -> R<()> {
        let db = self.db;
        let what = self.target_name(target.expr);
        let dims = ty::array_of(db, p.t).map(|x| x.1);
        let mut vals = Vec::new();
        for el in elems {
            let Some(v) = el.value else {
                return Err(self.cx.ice(span, "null element in a value waveform"));
            };
            let at = match el.after {
                Some(a) => self.scalar_expr(a)?,
                None => self.int(0),
            };
            let x = self.with_target_dope(target.expr, Some(p.desc), |fx| fx.expr(v))?;
            let (data, vd) = self.arr(x, span)?;
            // The lengths of the value are those of the target, also in the fields of a record
            // (for a record the check names the object a value is, else the target).
            if Ty::needs_desc(self.fb.program().types(), p.tid) {
                let name = match (dims, &db.exprs[v].kind) {
                    (None, ExprKind::Obj(o)) => ty::obj_desc(db, *o),
                    (None, _) => "target".into(),
                    (Some(_), _) => what.clone(),
                };
                self.check_value_desc(p.t, p.tid, vd, p.desc, &name, span)?;
            }
            vals.push((at, (data, vd)));
        }
        let (mode, reject) = match delay {
            Delay::Transport => (DriveMode::Transport, None),
            Delay::Default => (DriveMode::Inertial, None),
            Delay::Inertial { reject } => {
                let r = match reject {
                    Some(e) => Some(self.scalar_expr(*e)?),
                    None => None,
                };
                (DriveMode::Inertial, r)
            }
        };
        self.drive_part(p, whole, base, covered, &vals, mode, reject, span)
    }

    /// The part `steps` of composite signal `d` as a target of `n` waveform elements, and the
    /// leaf table and driver when one `SigScatter` drives it.
    #[allow(clippy::too_many_arguments)]
    fn target_part(
        &mut self,
        d: yavs_sem::DeclId,
        steps: &[crate::expr::Step<'_>],
        base: Result<u32, Reg>,
        covered: &[crate::RecLeaf],
        n: usize,
        target: ExprId,
        span: Span,
    ) -> R<(Option<(yavs_ir::ConstId, u32)>, crate::expr::SigPart)> {
        // A record signal, or a part of one that is a record or an array of records (a field, an
        // element, a slice), driven by one waveform element through its own drivers, one per
        // leaf in leaf order: one `SigScatter` instead of a drive per leaf (#677).
        let whole = match base {
            Ok(drv) if n == 1 && !covered.is_empty() => {
                self.scatter_table(d, steps, drv, covered, target, span)?
            }
            _ => None,
        };
        let p = if whole.is_some() {
            self.comp_head(d, steps, span)?
        } else {
            self.comp_select(d, steps, span)?
        };
        Ok((whole, p))
    }

    /// Every leaf of `p`, a part of a composite signal, driven with its elements of `vals` (a time
    /// and a value each, already checked against `p`).
    #[allow(clippy::too_many_arguments)]
    fn drive_part(
        &mut self,
        p: &crate::expr::SigPart,
        whole: Option<(yavs_ir::ConstId, u32)>,
        base: Result<u32, Reg>,
        covered: &[crate::RecLeaf],
        vals: &[(Reg, (Reg, Reg))],
        mode: DriveMode,
        reject: Option<Reg>,
        span: Span,
    ) -> R<()> {
        if let (Some((tab, driver)), [(after, (src, _))]) = (whole, vals) {
            let mut ops = vec![*after];
            let mut has = 0;
            if let Some(r) = reject {
                ops.push(r);
                has |= yavs_ir::SCATTER_REJECT;
            }
            if let Some(q) = p.part {
                ops.extend([q.first, q.outer]);
                has |= yavs_ir::SCATTER_PART;
            }
            let ops = self.fb.regs(&ops);
            self.emit(Inst::SigScatter {
                driver,
                src: *src,
                desc: p.desc,
                tab,
                ops,
                mode,
                has,
            });
            return Ok(());
        }
        for (leaf, sref, len) in &p.leaves {
            let pos = covered.iter().position(|l| l.path == leaf.path);
            let rel = &leaf.path[p.path.len()..];
            // Bytes per waveform element: the time, then the value rounded up to 8 bytes.
            let size = self.leaf_size(leaf, *len, span)?;
            let seven = self.int(7);
            let r = self.bin(IntOp::Add, size, seven);
            let eight = self.int(8);
            let q = self.bin(IntOp::Div, r, eight);
            let r8 = self.bin(IntOp::Mul, q, eight);
            let stride = self.bin(IntOp::Add, r8, eight);
            let n = self.int(vals.len() as i64);
            let total = self.bin(IntOp::Mul, stride, n);
            let wave = self.alloc(total);
            for (j, &(at, v)) in vals.iter().enumerate() {
                let jj = self.int(j as i64);
                let o = self.bin(IntOp::Mul, jj, stride);
                let e = self.reg(RegTy::Ptr);
                self.emit(Inst::Index {
                    dst: e,
                    base: wave,
                    pos: o,
                    stride: 1,
                });
                self.store(e, at, Width::B8);
                let va = self.offset(e, 8);
                self.leaf_of_value(leaf, rel, p.t, v, (va, *len), span)?;
            }
            match base {
                Ok(b) => {
                    let Some(k) = pos else {
                        return Err(self.cx.ice(span, "signal target outside its driver"));
                    };
                    self.emit(Inst::Drive {
                        driver: b + k as u32,
                        target: Some(*sref),
                        wave,
                        n,
                        mode,
                        reject,
                    });
                }
                // A signal parameter: the caller's slot of its first leaf plus the leaf's index.
                Err(b) => {
                    let k = self.int(i64::from(leaf.sig));
                    let slot = self.bin(IntOp::Add, b, k);
                    self.emit(Inst::DriveSlot {
                        slot,
                        target: *sref,
                        wave,
                        n,
                        mode,
                        reject,
                    });
                }
            }
        }
        Ok(())
    }

    /// Every leaf of the part `steps` of composite signal `d` disconnected through its driver.
    #[allow(clippy::too_many_arguments)]
    fn disconnect_part(
        &mut self,
        d: yavs_sem::DeclId,
        steps: &[crate::expr::Step<'_>],
        base: Result<u32, Reg>,
        covered: &[crate::RecLeaf],
        after: Reg,
        mode: DriveMode,
        span: Span,
    ) -> R<()> {
        let p = self.comp_select(d, steps, span)?;
        self.disconnect_leaves(&p, base, covered, after, mode, span)
    }

    /// Every leaf of the part `p` disconnected through its driver.
    fn disconnect_leaves(
        &mut self,
        p: &crate::expr::SigPart,
        base: Result<u32, Reg>,
        covered: &[crate::RecLeaf],
        after: Reg,
        mode: DriveMode,
        span: Span,
    ) -> R<()> {
        for (leaf, sref, _) in &p.leaves {
            let drv = match base {
                Ok(b) => {
                    let Some(k) = covered.iter().position(|l| l.path == leaf.path) else {
                        return Err(self.cx.ice(span, "signal target outside its driver"));
                    };
                    Ok(b + k as u32)
                }
                Err(b) => {
                    let k = self.int(i64::from(leaf.sig));
                    Err(self.bin(IntOp::Add, b, k))
                }
            };
            self.emit_disconnect(drv, *sref, after, mode);
        }
        Ok(())
    }

    /// `(a, b) <= v after t, ...` (LRM 10.5.2.1): each scalar element of the aggregate target is
    /// driven with the matching element of every waveform value (#350: through `walk_agg`, so
    /// records, nested aggregates and matrices too).
    fn drive_aggregate(
        &mut self,
        target: &Target,
        delay: &Delay,
        elems: &[yavs_sem::hir::WaveElem],
        span: Span,
    ) -> R<()> {
        let db = self.db;
        if self.agg_leaves(target.expr) != target.lsps.len() {
            return Err(self
                .cx
                .unsupported(span, "aggregate targets with choice lists"));
        }
        if elems.iter().any(|e| e.value.is_none()) {
            return self.drive_nulls(
                elems,
                delay,
                span,
                |fx, one, d| fx.drive_aggregate(target, d, one, span),
                |fx, after, mode| {
                    let mut leaves = Vec::with_capacity(target.lsps.len());
                    fx.agg_leaf_names(target.expr, &mut leaves);
                    for (&x, lsp) in leaves.iter().zip(&target.lsps) {
                        if let Some((d, steps, base, covered)) = fx.record_elem(lsp, x, span)? {
                            fx.disconnect_part(d, &steps, base, &covered, after, mode, span)?;
                            continue;
                        }
                        let drv = fx.leaf_driver(lsp, x, span)?;
                        let (_, sref, _) = fx.sig_name(x)?;
                        fx.emit_disconnect(drv, sref, after, mode);
                    }
                    Ok(())
                },
            );
        }
        let t = db.base(db.exprs[target.expr].subtype);
        let mut ats = Vec::with_capacity(elems.len());
        let mut vals = Vec::with_capacity(elems.len());
        for el in elems {
            let Some(v) = el.value else {
                return Err(self.cx.ice(span, "null element in a value waveform"));
            };
            ats.push(match el.after {
                Some(a) => self.scalar_expr(a)?,
                None => self.int(0),
            });
            vals.push(self.expr(v)?);
        }
        let (mode, reject) = match delay {
            Delay::Transport => (DriveMode::Transport, None),
            Delay::Default => (DriveMode::Inertial, None),
            Delay::Inertial { reject } => {
                let r = match reject {
                    Some(e) => Some(self.scalar_expr(*e)?),
                    None => None,
                };
                (DriveMode::Inertial, r)
            }
        };
        let mut next = 0;
        let lsps = &target.lsps;
        self.walk_agg(
            target.expr,
            t,
            &vals,
            span,
            &mut |fx, hit, subs, st| match hit {
                Hit::Flat(a, t) => {
                    let n = fx.agg_leaves(a);
                    let ls = &lsps[next..next + n];
                    next += n;
                    fx.drive_flat(ls, a, t, &ats, subs, mode, reject, span)
                }
                Hit::Leaf(x) => {
                    let lsp = &lsps[next];
                    next += 1;
                    fx.drive_leaf(lsp, x, &ats, subs, st, mode, reject, span)
                }
            },
        )
    }

    /// The target elements below aggregate target `e` that are not aggregates, in order.
    fn agg_leaf_names(&self, e: ExprId, out: &mut Vec<ExprId>) {
        match &self.db.exprs[e].kind {
            ExprKind::Aggregate { assocs, .. } => {
                for a in assocs.iter() {
                    self.agg_leaf_names(a.value, out);
                }
            }
            _ => out.push(e),
        }
    }

    /// The number of target elements below aggregate target `e` that are not aggregates.
    fn agg_leaves(&self, e: ExprId) -> usize {
        match &self.db.exprs[e].kind {
            ExprKind::Aggregate { assocs, .. } => {
                assocs.iter().map(|a| self.agg_leaves(a.value)).sum()
            }
            _ => 1,
        }
    }

    /// A leaf of an aggregate target signal assignment, `subs` its value for each waveform
    /// element (at times `ats`): a scalar signal, or a signal of a non-record array type.
    #[allow(clippy::too_many_arguments)]
    fn drive_leaf(
        &mut self,
        lsp: &Lsp,
        x: ExprId,
        ats: &[Reg],
        subs: &[crate::expr::V],
        from: yavs_sem::SubtypeId,
        mode: DriveMode,
        reject: Option<Reg>,
        span: Span,
    ) -> R<()> {
        let db = self.db;
        let st = db.exprs[x].subtype;
        let t = db.base(st);
        if let Some((d, steps, base, covered)) = self.record_elem(lsp, x, span)? {
            let (whole, p) = self.target_part(d, &steps, base, &covered, subs.len(), x, span)?;
            let what = self.target_name(x);
            let mut vals = Vec::with_capacity(subs.len());
            for (&at, &v) in ats.iter().zip(subs) {
                let (data, vd) = self.arr(v, span)?;
                if Ty::needs_desc(self.fb.program().types(), p.tid) {
                    self.check_value_desc(p.t, p.tid, vd, p.desc, &what, span)?;
                }
                vals.push((at, (data, vd)));
            }
            return self.drive_part(&p, whole, base, &covered, &vals, mode, reject, span);
        }
        if let Some((elem, _)) = ty::array_of(db, t) {
            let vtid = self.ty(t, span)?;
            // Whole values are copied as they are; only a scalar element gives a stride.
            let vw = if self.is_general(t, span)? {
                Width::B1
            } else {
                self.elem_scalar(elem, span)?.2
            };
            let mut vals = Vec::with_capacity(subs.len());
            for (&at, &v) in ats.iter().zip(subs) {
                vals.push((at, self.arr(v, span)?));
            }
            self.drive_piece(lsp, x, vtid, vw, &vals, None, mode, reject, span)?;
            return Ok(());
        }
        let mut xs = Vec::with_capacity(subs.len());
        for (&at, &v) in ats.iter().zip(subs) {
            xs.push((at, self.scal(v, span)?));
        }
        self.drive_scalar(lsp, x, &xs, from, mode, reject, span)
    }

    /// `drive_aggregate` for an aggregate target `agg` of a one-dimensional array of scalars
    /// (type `t`) whose leaves have the signals `lsps`.
    #[allow(clippy::too_many_arguments)]
    fn drive_flat(
        &mut self,
        lsps: &[Lsp],
        agg: ExprId,
        t: TypeId,
        ats: &[Reg],
        subs: &[crate::expr::V],
        mode: DriveMode,
        reject: Option<Reg>,
        span: Span,
    ) -> R<()> {
        let db = self.db;
        let ExprKind::Aggregate { assocs, .. } = &db.exprs[agg].kind else {
            return Err(self.cx.ice(span, "aggregate target is not an aggregate"));
        };
        let Some((esub, 1)) = ty::array_of(db, t) else {
            return Err(self.cx.ice(span, "flat aggregate target of a non-array"));
        };
        let vtid = self.ty(t, span)?;
        let vlogic = yavs_ir::Ty::logic_leaf(self.fb.program().types(), vtid).is_some();
        let vbias = self.code_bias(vtid);
        let (_, rt, vw) = self.elem_scalar(esub, span)?;
        let mut vals = Vec::with_capacity(subs.len());
        for (&at, &v) in ats.iter().zip(subs) {
            vals.push((at, self.arr(v, span)?));
        }
        let named = self.named_target_positions(assocs, t, 0, span)?;
        // The position of the next positional element; a 2008 slice piece takes as many
        // elements as its target has, from there.
        // The aggregate must cover every value exactly (LRM 10.5.2.1), checked first.
        if let Some(want) = self.cover_dope(assocs, named.as_deref(), true, span)? {
            let what = self.msg("target", Dir::To);
            for &(_, (_, dope)) in &vals {
                self.emit(Inst::SubtypeCheck {
                    dope,
                    want,
                    dims: 1,
                    what,
                });
            }
        }
        let mut k = self.int(0);
        for (i, (a, lsp)) in assocs.iter().zip(lsps.iter()).enumerate() {
            if a.slice_piece {
                let len = self.drive_piece(
                    lsp,
                    a.value,
                    vtid,
                    vw,
                    &vals,
                    Some((k, named.as_ref().map(|ps| ps[i]))),
                    mode,
                    reject,
                    span,
                )?;
                k = self.bin(IntOp::Add, k, len);
                continue;
            }
            let next = match a.choices.first() {
                None => {
                    let one = self.int(1);
                    Some(self.bin(IntOp::Add, k, one))
                }
                _ => None,
            };
            let pos = match a.choices.first() {
                None => k,
                Some(Choice::Expr(_)) if let Some(ps) = &named => self.int(ps[i].0),
                Some(&Choice::Expr(c)) => {
                    let dopes: Vec<Reg> = vals.iter().map(|&(_, (_, d))| d).collect();
                    self.lone_choice(c, t, &dopes, span)?;
                    self.int(0)
                }
                _ => return Err(self.cx.ice(span, "unmapped aggregate target choice")),
            };
            let mut xs = Vec::with_capacity(vals.len());
            for &(at, (data, dope)) in &vals {
                let x = if vlogic {
                    let count = self.dope_len(dope);
                    let one = self.int(1);
                    let last = self.bin(IntOp::Sub, count, one);
                    let idx = self.bin(IntOp::Sub, last, pos);
                    let c = self.reg(RegTy::I64);
                    self.emit(Inst::LGet {
                        dst: c,
                        base: data,
                        idx,
                    });
                    self.dec(c, vbias)
                } else {
                    let p = self.reg(RegTy::Ptr);
                    self.emit(Inst::Index {
                        dst: p,
                        base: data,
                        pos,
                        stride: vw.bytes(),
                    });
                    self.load(p, vw, rt)
                };
                xs.push((at, x));
            }
            self.drive_scalar(lsp, a.value, &xs, esub, mode, reject, span)?;
            if let Some(next) = next {
                k = next;
            }
        }
        Ok(())
    }

    /// Drive the array signal `x` (the signal of `lsp`) with the values `vals` (a time and an
    /// array value each of IR type `vtid`, element width `vw`): the whole value (`pos` is
    /// `None`), or its elements from position `k` on, at the position of the named choice
    /// (`pos` is `Some((k, named))`). Returns the number of elements driven.
    #[allow(clippy::too_many_arguments)]
    fn drive_piece(
        &mut self,
        lsp: &Lsp,
        x: ExprId,
        vtid: yavs_ir::TyId,
        vw: Width,
        vals: &[(Reg, (Reg, Reg))],
        pos: Option<(Reg, Option<(i64, i64)>)>,
        mode: DriveMode,
        reject: Option<Reg>,
        span: Span,
    ) -> R<Reg> {
        let vlogic = yavs_ir::Ty::logic_leaf(self.fb.program().types(), vtid).is_some();
        let drv = self.leaf_driver(lsp, x, span)?;
        let (_, sref, tdope) = self.sig_name(x)?;
        let Some(td) = tdope else {
            return Err(self.cx.ice(span, "slice piece of a scalar signal"));
        };
        let k = match pos {
            Some((_, Some(named))) => self.named_piece(named, td),
            Some((k, None)) => k,
            None => {
                // A whole value for the whole signal: the lengths must agree, at every level.
                let t = self.db.base(self.db.exprs[x].subtype);
                for &(_, (_, dope)) in vals {
                    self.check_value_desc(t, vtid, dope, td, "target", span)?;
                }
                self.int(0)
            }
        };
        let len = self.dope_len(td);
        let size = self.size_of(vtid, td);
        // Bytes per waveform element: the time, then the value rounded up to 8 bytes.
        let seven = self.int(7);
        let r = self.bin(IntOp::Add, size, seven);
        let eight = self.int(8);
        let q = self.bin(IntOp::Div, r, eight);
        let r8 = self.bin(IntOp::Mul, q, eight);
        let stride = self.bin(IntOp::Add, r8, eight);
        let nv = self.int(vals.len() as i64);
        let total = self.bin(IntOp::Mul, stride, nv);
        let wave = self.alloc(total);
        for (j, &(at, (data, dope))) in vals.iter().enumerate() {
            let jj = self.int(j as i64);
            let o = self.bin(IntOp::Mul, jj, stride);
            let e = self.reg(RegTy::Ptr);
            self.emit(Inst::Index {
                dst: e,
                base: wave,
                pos: o,
                stride: 1,
            });
            self.store(e, at, Width::B8);
            let va = self.offset(e, 8);
            if vlogic {
                // Planes hold the leftmost element last.
                let count = self.layout_count(vtid, dope);
                let n = self.layout_count(vtid, td);
                let r = self.bin(IntOp::Sub, count, k);
                let src_off = self.bin(IntOp::Sub, r, n);
                let z = self.int(0);
                self.emit(Inst::LCopy {
                    dst: va,
                    dst_off: z,
                    src: data,
                    src_off,
                    n,
                });
            } else {
                let p = self.reg(RegTy::Ptr);
                self.emit(Inst::Index {
                    dst: p,
                    base: data,
                    pos: k,
                    stride: vw.bytes(),
                });
                self.emit(Inst::Copy {
                    dst: va,
                    src: p,
                    bytes: size,
                });
            }
        }
        self.emit_drive(drv, sref, wave, nv, mode, reject);
        Ok(len)
    }

    /// Drive the scalar signal `x` (the signal of `lsp`) with the values `xs` (a time and a
    /// value of subtype `from` each).
    #[allow(clippy::too_many_arguments)]
    fn drive_scalar(
        &mut self,
        lsp: &Lsp,
        x: ExprId,
        xs: &[(Reg, Reg)],
        from: yavs_sem::SubtypeId,
        mode: DriveMode,
        reject: Option<Reg>,
        span: Span,
    ) -> R<()> {
        let db = self.db;
        let drv = self.leaf_driver(lsp, x, span)?;
        let (_, sref, tdope) = self.sig_name(x)?;
        if tdope.is_some() {
            return Err(self
                .cx
                .unsupported(span, "array elements of aggregate signal targets"));
        }
        let st = db.exprs[x].subtype;
        let ttid = self.ty(db.base(st), span)?;
        let tlogic = yavs_ir::Ty::logic_leaf(self.fb.program().types(), ttid).is_some();
        let tbias = self.code_bias(ttid);
        let (_, _, tw) = self.scalar(st, span)?;
        let stride = if tlogic { 8 + 32 } else { 16 };
        let wave = self.alloc_n(stride * xs.len() as u32);
        let what = self.target_name(x);
        let formal = self
            .cx
            .root_decl(db, lsp.root)
            .filter(|d| self.sig_bounds.contains_key(d));
        for (j, &(at, v)) in xs.iter().enumerate() {
            self.check_scalar(v, Some(from), st, &what, span)?;
            if let Some(f) = formal {
                self.check_actual(f, v);
            }
            let e = self.offset(wave, stride * j as u32);
            self.store(e, at, Width::B8);
            let va = self.offset(e, 8);
            if tlogic {
                let z = self.int(0);
                let c = self.enc(v, tbias);
                self.emit(Inst::LSet {
                    base: va,
                    idx: z,
                    v: c,
                });
            } else {
                self.store(va, v, tw);
            }
        }
        let n = self.int(xs.len() as i64);
        self.emit_drive(drv, sref, wave, n, mode, reject);
        Ok(())
    }

    /// In a checked body (`func::checked_func_of`, #1181): value `v` driven through scalar
    /// signal formal `formal` belongs to the subtype of its actual, whose bounds the caller
    /// passed (LRM 14.7.3: the formal denotes the actual, so `v` becomes its driving value).
    pub(crate) fn check_actual(&mut self, formal: yavs_sem::DeclId, v: Reg) {
        let Some(&off) = self.sig_bounds.get(&formal) else {
            return;
        };
        let db = self.db;
        let DeclKind::Object(o) = &db.decls[formal].kind else {
            return;
        };
        let t = db.base(o.subtype);
        let rt = if ty::is_real(db, t) {
            RegTy::F64
        } else {
            RegTy::I64
        };
        let (lo, hi) = self.sig_bounds_of(off, rt);
        let what = format!(
            "actual of signal parameter {}",
            db.decls[formal].name.to_string().to_ascii_uppercase()
        );
        let tn = db.types[t].name.text.as_str().to_ascii_uppercase();
        let what = self.msg_ty(&what, Dir::To, &tn, t);
        if rt == RegTy::F64 {
            self.emit(Inst::FCheck { v, lo, hi, what });
        } else {
            self.emit(Inst::Check {
                kind: CheckKind::Range,
                v,
                lo,
                hi,
                what,
            });
        }
    }

    /// The caller's driver slot of signal parameter `root`, the target of `lsp`: for a record
    /// formal that of its first leaf. `None` when the target is no parameter.
    fn param_slot(&mut self, lsp: &Lsp, root: yavs_sem::DeclId, span: Span) -> R<Option<Reg>> {
        if !matches!(lsp.root, ObjRoot::Decl(_)) {
            return Ok(None);
        }
        match self.cx.objs.get(&root).copied() {
            Some(Obj::SignalRef { out: true, .. }) => Ok(Some(self.driver_slot_of(root, span)?)),
            Some(Obj::RecSignal(Some(p))) if p.out => {
                let a = self.addr(p.space, p.slot_off());
                Ok(Some(self.load(a, Width::B8, RegTy::I64)))
            }
            Some(Obj::SignalRef { out: false, .. } | Obj::RecSignal(Some(_))) => {
                Err(self.cx.ice(span, "assignment to an `in` signal parameter"))
            }
            _ => Ok(None),
        }
    }

    /// The driver of leaf `x` of an aggregate target (the signal of `lsp`): the process's slot,
    /// or for a signal parameter the caller's slot of that leaf (#610).
    fn leaf_driver(&mut self, lsp: &Lsp, x: ExprId, span: Span) -> R<Result<u32, Reg>> {
        let Some(root) = self.cx.root_decl(self.db, lsp.root) else {
            return Ok(Ok(self.driver_of(lsp)?));
        };
        let Some(base) = self.param_slot(lsp, root, span)? else {
            return Ok(Ok(self.driver_of(lsp)?));
        };
        if let Some((d, steps)) = self.comp_steps(x) {
            let path: Vec<u32> = steps
                .iter()
                .filter_map(|s| match *s {
                    crate::expr::Step::Field(n) => Some(n),
                    _ => None,
                })
                .collect();
            let leaves = self.leaves_under(d, &path);
            if let [l] = leaves.as_slice() {
                let k = self.int(i64::from(l.sig));
                return Ok(Err(self.bin(IntOp::Add, base, k)));
            }
        }
        Ok(Err(base))
    }

    /// `Drive` or `DriveSlot` of a waveform through driver `drv`.
    fn emit_drive(
        &mut self,
        drv: Result<u32, Reg>,
        target: Reg,
        wave: Reg,
        n: Reg,
        mode: DriveMode,
        reject: Option<Reg>,
    ) {
        self.emit(match drv {
            Ok(driver) => Inst::Drive {
                driver,
                target: Some(target),
                wave,
                n,
                mode,
                reject,
            },
            Err(slot) => Inst::DriveSlot {
                slot,
                target,
                wave,
                n,
                mode,
                reject,
            },
        });
    }

    fn drive(&mut self, target: &Target, delay: &Delay, w: &Waveform, span: Span) -> R<()> {
        let db = self.db;
        let Waveform::Elements(elems) = w else {
            return Ok(()); // `unaffected`
        };
        if self.two && resolved_target(db, target.expr) {
            for v in elems.iter().filter_map(|e| e.value) {
                self.two_keep_z(v);
            }
        }
        if let ExprKind::Aggregate { .. } = &db.exprs[target.expr].kind {
            return self.drive_aggregate(target, delay, elems, span);
        }
        let [lsp] = &target.lsps[..] else {
            return Err(self.cx.unsupported(span, "aggregate signal targets"));
        };
        let Some(root) = self.cx.root_decl(self.db, lsp.root) else {
            return Err(self.cx.unsupported(
                lsp.span,
                "assignments to external names and implicit signals",
            ));
        };
        let mut param_slot = self.param_slot(lsp, root, span)?;
        let mut slot = match param_slot {
            Some(_) => 0,
            None => self.driver_of(lsp)?,
        };
        if let Some((d, steps)) = self.comp_steps(target.expr) {
            let path: Vec<u32> = steps
                .iter()
                .filter_map(|s| match *s {
                    crate::expr::Step::Field(n) => Some(n),
                    _ => None,
                })
                .collect();
            let leaves = self.leaves_under(d, &path);
            let covered = self.leaves_under(d, &crate::func::lsp_fields(lsp));
            let base = param_slot.map_or(Ok(slot), Err);
            if !matches!(leaves.as_slice(), [l] if l.path == path) {
                return self.drive_record(d, &steps, base, &covered, target, delay, elems, span);
            }
            match param_slot {
                // A parameter's leaf `k` is driven through the caller's slot plus `k`.
                Some(b) => {
                    let k = self.int(i64::from(leaves[0].sig));
                    param_slot = Some(self.bin(IntOp::Add, b, k));
                }
                None => slot += covered.iter().position(|l| l.path == path).unwrap_or(0) as u32,
            }
        }
        let (_, sref, tdope) = self.sig_name(target.expr)?;
        let st = db.exprs[target.expr].subtype;
        let tid = self.ty(db.base(st), span)?;
        let logic = yavs_ir::Ty::logic_leaf(self.fb.program().types(), tid).is_some();
        // Bytes per waveform element: the time, then the value rounded up to 8 bytes.
        let (stride, size) = match tdope {
            Some(dope) => {
                let size = self.size_of(tid, dope);
                let seven = self.int(7);
                let r = self.bin(IntOp::Add, size, seven);
                let eight = self.int(8);
                let q = self.bin(IntOp::Div, r, eight);
                let r8 = self.bin(IntOp::Mul, q, eight);
                (self.bin(IntOp::Add, r8, eight), Some(size))
            }
            None => (self.int(if logic { 8 + 32 } else { 16 }), None),
        };
        let what = self.target_name(target.expr);
        let drv = param_slot.map_or(Ok(slot), Err);
        let formal = self.sig_bounds.contains_key(&root).then_some(root);
        if elems.iter().any(|e| e.value.is_none()) {
            return self.drive_nulls(
                elems,
                delay,
                span,
                |fx, one, d| {
                    let (mode, reject) = fx.drive_mode(d)?;
                    let (wave, n) = fx.with_target_dope(target.expr, tdope, |fx| {
                        fx.wave_of(
                            one, st, tid, tdope, size, stride, logic, &what, formal, span,
                        )
                    })?;
                    fx.emit_drive(drv, sref, wave, n, mode, reject);
                    Ok(())
                },
                |fx, after, mode| {
                    fx.emit_disconnect(drv, sref, after, mode);
                    Ok(())
                },
            );
        }
        let (wave, n) = self.with_target_dope(target.expr, tdope, |fx| {
            fx.wave_of(
                elems, st, tid, tdope, size, stride, logic, &what, formal, span,
            )
        })?;
        let (mode, reject) = self.drive_mode(delay)?;
        self.emit_drive(drv, sref, wave, n, mode, reject);
        Ok(())
    }

    /// `f` with the descriptor `dope` of the slice target `target` standing for the target's
    /// subtype, so an aggregate value takes its bounds from it and does not evaluate the range
    /// again (#1157); any other target runs `f` as it is.
    pub(crate) fn with_target_dope<T>(
        &mut self,
        target: ExprId,
        dope: Option<Reg>,
        f: impl FnOnce(&mut Self) -> R<T>,
    ) -> R<T> {
        let x = &self.db.exprs[target];
        let (ExprKind::Slice { .. }, Some(d)) = (&x.kind, dope) else {
            return f(self);
        };
        let outer = self.target_dope.replace((x.subtype, d));
        let r = f(self);
        self.target_dope = outer;
        r
    }

    /// A waveform of value elements for one signal target as `n` records of `stride` bytes: the
    /// delay, then the value (`Inst::Drive`'s layout).
    #[allow(clippy::too_many_arguments)]
    fn wave_of(
        &mut self,
        elems: &[yavs_sem::hir::WaveElem],
        st: yavs_sem::SubtypeId,
        tid: yavs_ir::TyId,
        tdope: Option<Reg>,
        size: Option<Reg>,
        stride: Reg,
        logic: bool,
        what: &str,
        formal: Option<yavs_sem::DeclId>,
        span: Span,
    ) -> R<(Reg, Reg)> {
        let db = self.db;
        let n = self.int(elems.len() as i64);
        let total = self.bin(IntOp::Mul, stride, n);
        let wave = self.alloc(total);
        for (k, el) in elems.iter().enumerate() {
            let Some(v) = el.value else {
                return Err(self.cx.ice(span, "null element in a value waveform"));
            };
            let kk = self.int(k as i64);
            let o = self.bin(IntOp::Mul, kk, stride);
            let at = self.reg(RegTy::Ptr);
            self.emit(Inst::Index {
                dst: at,
                base: wave,
                pos: o,
                stride: 1,
            });
            let t = self.delay_time(el.after)?;
            self.store(at, t, Width::B8);
            let va = self.offset(at, 8);
            match (tdope, size) {
                (Some(dope), Some(size)) => {
                    let val = self.expr(v)?;
                    let (data, vd) = self.arr(val, span)?;
                    let t = db.base(st);
                    let tid = self.ty(t, span)?;
                    self.check_value_desc(t, tid, vd, dope, what, span)?;
                    self.emit(Inst::Copy {
                        dst: va,
                        src: data,
                        bytes: size,
                    });
                }
                _ => {
                    let (_, _, vw) = self.scalar(st, span)?;
                    let r = self.value_scalar(v)?;
                    self.check_scalar(r, Some(db.exprs[v].subtype), st, what, span)?;
                    if let Some(f) = formal {
                        self.check_actual(f, r);
                    }
                    if logic {
                        let z = self.int(0);
                        let bias = self.code_bias(tid);
                        let r = self.enc(r, bias);
                        self.emit(Inst::LSet {
                            base: va,
                            idx: z,
                            v: r,
                        });
                    } else {
                        self.store(va, r, vw);
                    }
                }
            }
        }
        Ok((wave, n))
    }

    /// The delay mechanism of an assignment and its pulse rejection limit.
    fn drive_mode(&mut self, delay: &Delay) -> R<(DriveMode, Option<Reg>)> {
        Ok(match delay {
            Delay::Transport => (DriveMode::Transport, None),
            Delay::Default => (DriveMode::Inertial, None),
            Delay::Inertial { reject } => {
                let r = match reject {
                    Some(e) => Some(self.scalar_expr(*e)?),
                    None => None,
                };
                (DriveMode::Inertial, r)
            }
        })
    }

    /// The delay of a waveform element in femtoseconds, checked to be non-negative.
    fn delay_time(&mut self, after: Option<ExprId>) -> R<Reg> {
        let Some(a) = after else {
            return Ok(self.int(0));
        };
        let t = self.scalar_expr(a)?;
        let z = self.int(0);
        let max = self.int(i64::MAX);
        let m = self.msg_st(
            "delay of a waveform element",
            Dir::To,
            "",
            self.db.exprs[a].subtype,
        );
        self.emit(Inst::Check {
            kind: CheckKind::Range,
            v: t,
            lo: z,
            hi: max,
            what: m,
        });
        Ok(t)
    }

    /// A waveform with null elements (LRM 10.5.2.2, #352): one transaction per element in order.
    /// The first has the assignment's delay mechanism and preempts the driver's later
    /// transactions; the others are transport, which adds them after it. `value` drives one
    /// value element, `null` disconnects the target at its time and in its mode.
    fn drive_nulls(
        &mut self,
        elems: &[yavs_sem::hir::WaveElem],
        delay: &Delay,
        span: Span,
        mut value: impl FnMut(&mut Self, &[yavs_sem::hir::WaveElem], &Delay) -> R<()>,
        mut null: impl FnMut(&mut Self, Reg, DriveMode) -> R<()>,
    ) -> R<()> {
        for (k, el) in elems.iter().enumerate() {
            let d = if k == 0 { delay } else { &Delay::Transport };
            if el.value.is_some() {
                value(self, &elems[k..=k], d)?;
                continue;
            }
            let (mode, reject) = self.drive_mode(d)?;
            if reject.is_some() {
                return Err(self
                    .cx
                    .unsupported(span, "a pulse rejection limit with a null first element"));
            }
            let after = self.delay_time(el.after)?;
            null(self, after, mode)?;
        }
        Ok(())
    }

    /// `Disconnect` or `DisconnectSlot` of a target through driver `drv`.
    fn emit_disconnect(&mut self, drv: Result<u32, Reg>, target: Reg, after: Reg, mode: DriveMode) {
        self.emit(match drv {
            Ok(driver) => Inst::Disconnect {
                driver,
                target: Some(target),
                after: Some(after),
                mode,
            },
            Err(slot) => Inst::DisconnectSlot {
                slot,
                target,
                after: Some(after),
                mode,
            },
        });
    }

    /// `WaitOn` for each signal of a sensitivity list.
    pub fn wait_on(&mut self, sens: &[Lsp]) -> R<()> {
        for l in sens {
            let Some(d) = (match l.root {
                ObjRoot::ImplicitSignal(d) => Some(d),
                r => self.cx.root_decl(self.db, r),
            }) else {
                return Err(self.cx.unsupported(l.span, "sensitivity to external names"));
            };
            let steps: Vec<_> = l
                .path
                .iter()
                .map(|s| match s {
                    LspStep::Field(n) => crate::expr::Step::Field(*n),
                    LspStep::Index(ix) => crate::expr::Step::Index(ix),
                    LspStep::Slice(r) => crate::expr::Step::Slice(r),
                    LspStep::Rebase(st) => crate::expr::Step::Rebase(*st),
                })
                .collect();
            if matches!(self.cx.objs.get(&d), Some(Obj::RecSignal(_))) {
                // A composite signal: the selected elements of every leaf below the prefix.
                let p = self.comp_select(d, &steps, l.span)?;
                for (_, s, _) in p.leaves {
                    self.emit(Inst::WaitOn { sig: s });
                }
                continue;
            }
            let s = match &steps[..] {
                [] => self.sig_of(d, l.span)?,
                // Indices, slices and alias subtypes by the one walk of `sig_steps`.
                steps => self.sig_steps(d, steps, l.span)?.0,
            };
            self.emit(Inst::WaitOn { sig: s });
        }
        Ok(())
    }

    /// The signals evaluating `e` reads, as the sensitivity set of a `wait until` without
    /// `on` and of a port actual's equivalent process (LRM 10.2, 6.5.6.3): every signal named,
    /// through aliases, with those of indices, slice bounds, aggregate choices and calls'
    /// actuals; each as a whole object (a part's static index may lie outside its range where
    /// that part is never evaluated: `n < 4 and v(n)'event`).
    pub fn signals_in(&self, e: ExprId, out: &mut Vec<Lsp>) {
        let mut parts = Vec::new();
        self.db.reads(e, &mut parts);
        for mut l in parts {
            if !out.iter().any(|x| x.root == l.root) {
                l.path = Box::new([]);
                out.push(l);
            }
        }
    }

    fn wait(
        &mut self,
        on: &[Lsp],
        until: Option<ExprId>,
        timeout: Option<ExprId>,
        _span: Span,
    ) -> R<()> {
        let mut sens = on.to_vec();
        if sens.is_empty()
            && let Some(u) = until
        {
            self.signals_in(u, &mut sens);
        }
        let t = match timeout {
            Some(e) => {
                let t = self.scalar_expr(e)?;
                let z = self.int(0);
                let max = self.int(i64::MAX);
                let m = self.msg_st(
                    "timeout of a wait statement",
                    Dir::To,
                    "",
                    self.db.exprs[e].subtype,
                );
                self.emit(Inst::Check {
                    kind: CheckKind::Range,
                    v: t,
                    lo: z,
                    hi: max,
                    what: m,
                });
                Some(t)
            }
            None => None,
        };
        let Some(until) = until else {
            self.wait_on(&sens)?;
            if let Some(t) = t {
                self.emit(Inst::WaitFor { t });
            }
            self.emit(Inst::Suspend { resume: 0 });
            return Ok(());
        };
        // The deadline outlives the suspension, so it lives in the frame (ir.md 1.2).
        let deadline = t.map(|t| {
            let off = self.fb.slot(8, 8);
            let now = self.reg(RegTy::I64);
            self.emit(Inst::Now { dst: now });
            let d = self.bin(IntOp::Add, now, t);
            let a = self.addr(Space::Frame(self.depth), off);
            self.store(a, d, Width::B8);
            off
        });
        let (top, exit) = (self.block(), self.block());
        self.jump(top);
        self.at(top);
        self.wait_edge(until)?;
        self.wait_on(&sens)?;
        if let Some(off) = deadline {
            let a = self.addr(Space::Frame(self.depth), off);
            let d = self.load(a, Width::B8, RegTy::I64);
            self.emit(Inst::WaitAt { t: d });
        }
        self.emit(Inst::Suspend { resume: 0 });
        if deadline.is_some() {
            let to = self.reg(RegTy::I64);
            self.emit(Inst::TimedOut { dst: to });
            let check = self.block();
            self.branch(to, exit, check);
            self.at(check);
        }
        let c = match self.wait_level(until, &sens, timeout.is_some())? {
            Some(c) => c,
            None => self.wait_cond(until)?,
        };
        self.branch(c, exit, top);
        self.at(exit);
        Ok(())
    }

    fn return_(&mut self, v: Option<ExprId>, span: Span) -> R<()> {
        let db = self.db;
        let (Some(e), Some(ret)) = (v, self.ret) else {
            self.ret_term(None);
            return Ok(());
        };
        let val = self.expr(e)?;
        match val {
            crate::expr::V::S(r) => {
                self.check_scalar(
                    r,
                    Some(db.exprs[e].subtype),
                    ret,
                    &format!("the result of {}", self.name),
                    span,
                )?;
                self.ret_term(Some(r));
            }
            crate::expr::V::A(data, dope)
                if !self.ret_flat && self.is_general(db.base(ret), span)? =>
            {
                let t = db.base(ret);
                let tid = self.ty(t, span)?;
                let mut dope = dope;
                // A result subtype that constrains nothing keeps the value's descriptor.
                if !crate::composite::open_subtype(db, ret)
                    && let Some(want) = self.desc_of(ret, Some(dope), span)?
                {
                    self.check_desc(
                        t,
                        tid,
                        dope,
                        want,
                        &format!("the result of {}", self.name),
                        span,
                    )?;
                    dope = want;
                }
                // The descriptor may live in this frame: copy it out with the result.
                let nd = self.copy_desc(tid, dope);
                let fat = self.alloc_n(16);
                self.store(fat, data, Width::B8);
                let d = self.offset(fat, 8);
                self.store(d, nd, Width::B8);
                self.fat_root(fat);
                self.ret_term(Some(fat));
            }
            crate::expr::V::A(data, mut dope) => {
                let dims = ty::array_of(db, db.base(ret)).map_or(1, |x| x.1);
                if let Some(want) = self.subtype_dope(ret, span)? {
                    let m = self.msg(&format!("the result of {}", self.name), Dir::To);
                    self.emit(Inst::SubtypeCheck {
                        dope,
                        want,
                        dims,
                        what: m,
                    });
                    dope = want;
                }
                if self.ret_flat {
                    // The pair keeps a heap object the data is in to the caller's statement end,
                    // as the pair of an array result does; the optimiser drops one it can prove
                    // off the heap.
                    let keep = self.alloc_n(16);
                    self.store(keep, data, Width::B8);
                    let z = self.int(0);
                    let d = self.offset(keep, 8);
                    self.store(d, z, Width::B8);
                    self.fat_root(keep);
                    let (left, right, dir) = self.dope_bounds(dope);
                    self.emit(Inst::RetBounds { left, right, dir });
                    self.ret_term(Some(data));
                    return Ok(());
                }
                // The descriptor may live in this frame: copy it out with the result.
                let bytes = 24 * u32::from(dims);
                let nd = self.alloc_n(bytes);
                let b = self.int(i64::from(bytes));
                self.emit(Inst::Copy {
                    dst: nd,
                    src: dope,
                    bytes: b,
                });
                let fat = self.alloc_n(16);
                self.store(fat, data, Width::B8);
                let d = self.offset(fat, 8);
                self.store(d, nd, Width::B8);
                self.fat_root(fat);
                self.ret_term(Some(fat));
            }
        }
        Ok(())
    }

    fn loop_(&mut self, id: StmtId, scheme: &LoopScheme, body: &[StmtId], span: Span) -> R<()> {
        let db = self.db;
        match scheme {
            LoopScheme::Forever => {
                let (head, exit) = (self.block(), self.block());
                self.jump(head);
                self.at(head);
                self.loops.push((id, head, exit));
                let r = self.stmts(body);
                self.loops.pop();
                if self.live {
                    self.jump(head);
                }
                self.at(exit);
                r
            }
            LoopScheme::While(c) => {
                let (head, b, exit) = (self.block(), self.block(), self.block());
                self.jump(head);
                self.at(head);
                let c = self.cond_expr(*c)?;
                self.branch(c, b, exit);
                self.at(b);
                self.cover_branch(self.cur, 0, CovArm::Body, None);
                self.loops.push((id, head, exit));
                let r = self.stmts(body);
                self.loops.pop();
                if self.live {
                    self.jump(head);
                }
                self.at(exit);
                r
            }
            LoopScheme::For { param, range } => {
                // A range that is not static is kept for the parameter's subtype
                // (`i'subtype`): left, right and, for a range record, the direction, read by
                // `Fx::range` as a declared range's (LRM 10.10, #1174).
                let key = match range {
                    RangeC::Explicit { left, right, .. }
                        if db.value(*left).is_none() || db.value(*right).is_none() =>
                    {
                        Some(*left)
                    }
                    RangeC::Record(e) => Some(*e),
                    _ => None,
                };
                if let Some(k) = key {
                    // A slot of an earlier lowering of this function is stale.
                    self.cx.decl_ranges.remove(&k);
                }
                let r = self.range(range, span)?;
                let pst = match &db.decls[*param].kind {
                    yavs_sem::decl::DeclKind::Object(o) => o.subtype,
                    _ => return Err(self.cx.ice(span, "loop parameter is not an object")),
                };
                if !matches!(
                    db.types[db.base(pst)].kind,
                    TypeKind::Integer
                        | TypeKind::Enum { .. }
                        | TypeKind::UniversalInteger
                        | TypeKind::Physical { .. }
                ) {
                    return Err(self.cx.ice(span, "loop over a non-discrete range"));
                }
                let tid = self.ty(db.base(pst), span)?;
                let name = db.decls[*param].name.to_string();
                let off = self.fb.local(&name, tid, 8, 8);
                let dyn_dir = matches!(r.dir, Dr::Dyn(_));
                let words = if key.is_none() {
                    1
                } else if dyn_dir {
                    3
                } else {
                    2
                };
                let kept = self.fb.slot(8 * words, 8);
                let roff = if key.is_some() { kept + 8 } else { kept };
                let p = self.addr(Space::Frame(self.depth), off);
                self.store(p, r.left, Width::B8);
                if let Some(k) = key {
                    let la = self.addr(Space::Frame(self.depth), kept);
                    self.store(la, r.left, Width::B8);
                    (self.cx.decl_ranges).insert(k, (Space::Frame(self.depth), kept));
                }
                let ra = self.addr(Space::Frame(self.depth), roff);
                self.store(ra, r.right, Width::B8);
                // The direction is kept in a slot only when it is known at run time; `1 to n`
                // steps by a constant.
                let doff = if dyn_dir {
                    let doff = if key.is_some() {
                        kept + 16
                    } else {
                        self.fb.slot(8, 8)
                    };
                    let dir = self.dir_reg(r.dir);
                    let da = self.addr(Space::Frame(self.depth), doff);
                    self.store(da, dir, Width::B8);
                    Some(doff)
                } else {
                    None
                };
                self.cx.objs.insert(
                    *param,
                    Obj::Scalar {
                        space: Space::Frame(self.depth),
                        off,
                        w: Width::B8,
                    },
                );
                let null = match r.dir {
                    Dr::Static(Direction::To) => self.cmp(CmpOp::Gt, r.left, r.right),
                    Dr::Static(Direction::Downto) => self.cmp(CmpOp::Lt, r.left, r.right),
                    Dr::Dyn(d) => {
                        let gt = self.cmp(CmpOp::Gt, r.left, r.right);
                        let lt = self.cmp(CmpOp::Lt, r.left, r.right);
                        let z = self.int(0);
                        let up = self.cmp(CmpOp::Eq, d, z);
                        self.select(up, gt, lt, RegTy::I64)
                    }
                };
                let (b, next, inc, exit) = (self.block(), self.block(), self.block(), self.block());
                self.branch(null, exit, b);
                self.at(b);
                self.cover_branch(self.cur, 0, CovArm::Body, None);
                self.loops.push((id, next, exit));
                let res = self.stmts(body);
                self.loops.pop();
                if self.live {
                    self.jump(next);
                }
                // `next`: stop at the right bound before stepping, so the parameter never
                // steps past it (no overflow at the type's bounds).
                self.at(next);
                let p = self.addr(Space::Frame(self.depth), off);
                let i = self.load(p, Width::B8, RegTy::I64);
                let ra = self.addr(Space::Frame(self.depth), roff);
                let right = self.load(ra, Width::B8, RegTy::I64);
                let last = self.cmp(CmpOp::Eq, i, right);
                self.branch(last, exit, inc);
                self.at(inc);
                let step = if let Some(doff) = doff {
                    let da = self.addr(Space::Frame(self.depth), doff);
                    let d = self.load(da, Width::B8, RegTy::I64);
                    let z = self.int(0);
                    let up = self.cmp(CmpOp::Eq, d, z);
                    let one = self.int(1);
                    let m1 = self.int(-1);
                    self.select(up, one, m1, RegTy::I64)
                } else {
                    self.int(if matches!(r.dir, Dr::Static(Direction::To)) {
                        1
                    } else {
                        -1
                    })
                };
                let n = self.bin(IntOp::Add, i, step);
                let p = self.addr(Space::Frame(self.depth), off);
                self.store(p, n, Width::B8);
                self.jump(b);
                self.at(exit);
                res
            }
        }
    }
}

impl<'a> Fx<'a, '_> {
    /// Target element `x` of an aggregate when it names a part of a composite signal with records
    /// (not one leaf): the signal, the steps, the first driver and the leaves `lsp` covers.
    #[allow(clippy::type_complexity)]
    fn record_elem(
        &mut self,
        lsp: &Lsp,
        x: ExprId,
        span: Span,
    ) -> R<
        Option<(
            yavs_sem::DeclId,
            Vec<crate::expr::Step<'a>>,
            Result<u32, Reg>,
            Vec<crate::RecLeaf>,
        )>,
    > {
        let Some((d, steps)) = self.comp_steps(x) else {
            return Ok(None);
        };
        let path: Vec<u32> = steps
            .iter()
            .filter_map(|s| match *s {
                crate::expr::Step::Field(n) => Some(n),
                _ => None,
            })
            .collect();
        if matches!(self.leaves_under(d, &path).as_slice(), [l] if l.path == path) {
            return Ok(None);
        }
        let slot = match self.cx.root_decl(self.db, lsp.root) {
            Some(root) => self.param_slot(lsp, root, span)?,
            None => None,
        };
        let base = match slot {
            Some(b) => Err(b),
            None => Ok(self.driver_of(lsp)?),
        };
        let covered = self.leaves_under(d, &crate::func::lsp_fields(lsp));
        Ok(Some((d, steps, base, covered)))
    }
}

/// Whether target `x` is (part of) a resolved signal: its own subtype, or that of a prefix, has a
/// resolution (an element of `std_logic_vector` is a `std_ulogic` of a resolved array, #1199),
/// or (part of) a signal formal, whose actual may be one (A91).
fn resolved_target(db: &yavs_sem::Db, mut x: ExprId) -> bool {
    loop {
        if db.is_resolved(db.exprs[x].subtype) {
            return true;
        }
        match &db.exprs[x].kind {
            ExprKind::Index { prefix, .. }
            | ExprKind::Slice { prefix, .. }
            | ExprKind::Field { prefix, .. } => x = *prefix,
            ExprKind::Obj(d) => {
                return matches!(&db.decls[*d].kind, yavs_sem::decl::DeclKind::Object(o)
                    if o.class == yavs_sem::decl::ObjClass::Signal && o.role == yavs_sem::decl::ObjRole::Param);
            }
            _ => return false,
        }
    }
}
