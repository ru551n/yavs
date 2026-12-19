//! Building the kernel model from an [`Elaborated`] design. `build_with` can be called any
//! number of times on the same design (in-process restart, rule 4).

use yavs_kernel::{
    Builder, Config, DriverId, EdgeTrigger, PortConv, ProcFlags, Process, Range, Resolution,
    SimControl, SimError,
};

use crate::hier::{Case, ImplicitKind, LeafRes};
use crate::{Elaborated, ProcInst};

fn usage(m: String) -> SimError {
    SimError::new(yavs_kernel::ErrorKind::Usage(m))
}

impl Elaborated {
    /// Process `pi` is a member of the cycle region.
    fn is_member(&self, pi: usize) -> bool {
        self.region
            .as_ref()
            .is_some_and(|r| r.members.binary_search(&pi).is_ok())
    }

    /// Kernel signal names, as texts show them: the leaf's object path, plus record fields.
    pub fn leaf_name(&self, l: crate::LeafId) -> String {
        let leaf = self.nets.leaf(l);
        let o = self.nets.obj(leaf.obj);
        let mut n = self.hier.dotted(o.scope);
        n.push('.');
        n.push_str(o.name.text.as_str());
        let mut shape = &o.shape;
        for &f in &leaf.path {
            loop {
                match shape {
                    crate::Shape::Array { elem, .. } => shape = elem,
                    crate::Shape::Record { fields, .. } => {
                        let (name, s) = &fields[f as usize];
                        n.push('.');
                        n.push_str(name.text.as_str());
                        shape = s;
                        break;
                    }
                    crate::Shape::Scalar { .. } => break,
                }
            }
        }
        n
    }

    /// The kernel name of a pack of leaves `a .. z` (#686): the path of the innermost record
    /// that holds them all.
    fn pack_name(&self, a: crate::LeafId, z: crate::LeafId) -> String {
        let (first, last) = (self.leaf_name(a), self.leaf_name(crate::LeafId(z.0 - 1)));
        let mut n = 0;
        for (i, (x, y)) in first.bytes().zip(last.bytes()).enumerate() {
            if x != y {
                break;
            }
            if x == b'.' {
                n = i;
            }
        }
        first[..n].to_string()
    }

    /// The kernel model. `make` creates the process object of each process instance, given
    /// its kernel drivers (in `ProcInst::drivers` order).
    pub fn build_with(
        &self,
        cfg: Config,
        make: impl FnMut(&ProcInst, &[DriverId]) -> Result<Box<dyn Process>, SimError>,
    ) -> Result<SimControl, SimError> {
        self.build_res(cfg, make, |_, _| {
            Err(usage(
                "user resolution functions need the lowered program (Elaborated::build)".into(),
            ))
        })
    }

    /// [`Elaborated::build_with`], with `res` giving the kernel resolver of a user
    /// resolution function.
    pub(crate) fn build_res(
        &self,
        cfg: Config,
        mut make: impl FnMut(&ProcInst, &[DriverId]) -> Result<Box<dyn Process>, SimError>,
        res: impl Fn(yavs_sem::DeclId, crate::LeafId) -> Result<(yavs_kernel::Resolver, bool), SimError>,
    ) -> Result<SimControl, SimError> {
        let mut b = Builder::new();
        let nets = &self.nets;
        let mut guards = Vec::new();
        let quiet = |k: usize| {
            self.region
                .as_ref()
                .is_some_and(|r| r.quiet.binary_search(&(k as u32)).is_ok())
        };
        for (k, &(a, z)) in nets.packs.iter().enumerate() {
            if z.0 != a.0 + 1 {
                // A pack of record leaves (#686): logic, unresolved or `resolved`, no guard.
                let len = nets.signal_len(yavs_kernel::SignalId(k as u32));
                let mut init = yavs_kernel::Value::Logic(yavs_kernel::LogicVec::new(
                    len as usize,
                    yavs_logic::StdULogic::U,
                ));
                let mut resolved = false;
                for l in a.0..z.0 {
                    let leaf = nets.leaf(crate::LeafId(l));
                    let base = nets.loc[l as usize].base;
                    crate::collapse::put_init(&mut init, base, &leaf.init, leaf.ty.len);
                    resolved |= matches!(leaf.resolution, Some(LeafRes::StdLogic));
                }
                let name = self.pack_name(a, z);
                let ty = yavs_kernel::SignalType::logic(len);
                let id = match resolved {
                    true => b.resolved_signal(&name, ty, &init, Resolution::StdLogic),
                    false => b.signal(&name, ty, &init),
                };
                debug_assert_eq!(id.0 as usize, k, "kernel signals in pack order");
                // Lean only when nothing asks any history of a leaf: `'last_event` of a field is
                // a part of the pack, which a lean signal answers exactly for whole blocks only.
                if (a.0..z.0).all(|l| self.bare.get(l as usize) == Some(&true)) {
                    b.lean_events(id);
                    b.no_history(id);
                }
                if quiet(k) || (a.0..z.0).all(|l| self.no_codes.get(l as usize) == Some(&true)) {
                    b.no_codes(id);
                }
                if quiet(k) {
                    b.quiet(id);
                }
                continue;
            }
            let i = a.index();
            let leaf = nets.leaf(a);
            let name = self.leaf_name(a);
            let id = match (&leaf.resolution, leaf.implicit) {
                (_, Some((k, src, r))) => {
                    let src = nets.kref(src, r);
                    let id = match k {
                        ImplicitKind::Stable(t) => b.stable_signal(src, t),
                        ImplicitKind::Quiet(t) => b.quiet_signal(src, t),
                        ImplicitKind::Delayed(t) => b.delayed_signal(src, t),
                        ImplicitKind::Transaction => b.transaction_signal(src),
                    };
                    for &(l, r) in &leaf.implicit_more {
                        b.implicit_source(id, nets.kref(l, r));
                    }
                    id
                }
                (None, None) => b.signal(&name, leaf.ty, &leaf.init),
                (Some(LeafRes::StdLogic), None) => {
                    b.resolved_signal(&name, leaf.ty, &leaf.init, Resolution::StdLogic)
                }
                // Joined into one resolved composite below.
                (Some(LeafRes::Whole(_)), None) => b.signal(&name, leaf.ty, &leaf.init),
                (Some(LeafRes::Func(d)), None) => {
                    // The flag: the function touches shared state (never updated in parallel).
                    let (f, serial) = res(*d, crate::LeafId(i as u32))?;
                    let id = b.resolved_signal(&name, leaf.ty, &leaf.init, Resolution::Func(f));
                    if serial {
                        b.serial_resolution(id);
                    }
                    id
                }
            };
            debug_assert_eq!(id.0 as usize, k, "kernel signals in pack order");
            if leaf.float {
                b.real_valued(id);
            }
            if self.lean.get(i) == Some(&true) {
                b.lean_events(id);
            }
            if self.bare.get(i) == Some(&true) {
                b.no_history(id);
            }
            if quiet(k) || self.no_codes.get(i) == Some(&true) {
                b.no_codes(id);
            }
            if quiet(k) {
                b.quiet(id);
            }
            if let Some(g) = leaf.guard {
                guards.push((id, g, leaf.disconnect));
            }
        }
        // Composites resolved as a whole (#193): one group per instance, one resolver each.
        for w in &self.nets.wholes {
            let Some(&(a, _)) = w.instances.first().and_then(|i| i.first()) else {
                continue;
            };
            if self.nets.leaf(a).implicit.is_some() {
                continue;
            }
            let (f, _) = res(w.func, a)?;
            for parts in &w.instances {
                let parts: Vec<_> = (parts.iter()).map(|&(l, r)| nets.kref(l, r)).collect();
                b.resolved_composite(&parts, f.clone());
            }
        }
        // After the groups: a leaf of a composite resolved as a whole is resolved by them.
        for (id, g, d) in guards {
            b.guard(id, g, d);
        }
        let sig = |&(l, r): &(crate::LeafId, yavs_kernel::Range)| nets.kref(l, r);
        let conv = |i: Option<u32>| -> Option<yavs_kernel::Converter> {
            let c = self.convs.get(i? as usize)?.clone();
            Some(std::sync::Arc::new(move |v: &[yavs_kernel::Value]| {
                c.apply(v)
            }))
        };
        let reads = |i: Option<u32>| match i {
            Some(i) => (self.nets.fn_reads.get(i as usize).into_iter().flatten())
                .map(sig)
                .collect(),
            None => Vec::new(),
        };
        for e in &self.nets.ports {
            let pc = PortConv {
                to_formal: conv(e.to_formal),
                to_actual: conv(e.to_actual),
                formal_reads: reads(e.to_formal),
                actual_reads: reads(e.to_actual),
            };
            b.port(sig(&e.formal), sig(&e.actual), e.mode, pc);
        }
        for (l, r, v) in &self.nets.consts {
            b.constant_source(nets.kref(*l, *r), v);
        }
        for e in &self.nets.conv_ports {
            let pc = PortConv {
                to_formal: conv(e.to_formal),
                to_actual: conv(e.to_actual),
                formal_reads: reads(e.to_formal),
                actual_reads: reads(e.to_actual),
            };
            let f: Vec<_> = e.formal.iter().map(sig).collect();
            let a: Vec<_> = e.actual.iter().map(sig).collect();
            b.port_parts(&f, &a, e.mode, pc);
        }
        // Counters in the lowered code (statement, branch, condition coverage) count each
        // activation, so the processes the kernel runs itself stay interpreted.
        let counters_off = self.ir.as_ref().is_none_or(|ir| ir.program.cov.is_empty());
        let mut region_ds: Vec<crate::RegionDriver> = Vec::new();
        for (pi, p) in self.procs.iter().enumerate() {
            // A member of the cycle region keeps its place in the process order (process ids
            // index `procs`) but runs nothing: the region process owns its drivers, made below.
            if self.is_member(pi) {
                let idle = |_: &mut yavs_kernel::Ctx<'_>| Ok(());
                let name = self.hier.dotted_in(p.scope, Case::Lrm);
                let pid = b.process(&name, ProcFlags::default(), &[], idle);
                // Its reports, which the region makes as it (`Ctx::report_as`), name it as the
                // normal mode does.
                if p.what.is_some() {
                    b.process_label(pid, self.proc_label(p));
                }
                continue;
            }
            // Drivers of one process on adjacent elements of one kernel signal that one target
            // names together (a whole record of a pack, #686) are one kernel driver; `ds` has
            // one entry per declaration. Fields assigned one by one keep a driver each: a
            // direct driver takes either single-element or vector entries in one run.
            let mut ds: Vec<DriverId> = Vec::with_capacity(p.drivers.len());
            let parts: Vec<_> = (p.drivers.iter())
                .map(|&d| nets.kpart(nets.drivers[d].leaf, nets.drivers[d].range))
                .collect();
            let target_of = |d: usize| p.lsps.iter().position(|l| l.iter().any(|e| e.0 == d));
            let mut i = 0;
            while i < parts.len() {
                let (s, mut r) = parts[i];
                let mut j = i + 1;
                let init = nets.drivers[p.drivers[i]].init.as_ref();
                while let Some(&(t, q)) = parts.get(j)
                    && init.is_none()
                    && nets.drivers[p.drivers[j]].init.is_none()
                    && t == s
                    && q.offset == r.offset + r.len
                    && target_of(p.drivers[j]) == target_of(p.drivers[i])
                {
                    r.len += q.len;
                    j += 1;
                }
                let id = b.driver(s.slice(r.offset, r.len));
                if let Some(v) = init {
                    b.driver_init(id, v);
                }
                // A driver of a guarded composite resolved as a whole is judged for
                // disconnection over the elements its targets name only (decisions.md
                // "Guarded record signals"); the rest it has for the whole source (#193).
                let leaf = nets.leaf(nets.drivers[p.drivers[i]].leaf);
                if leaf.guard.is_some() && matches!(leaf.resolution, Some(LeafRes::Whole(_))) {
                    let mut named: Vec<Range> = (p.lsps.iter().flatten())
                        .filter(|e| p.drivers[i..j].contains(&e.0))
                        .map(|&(_, l, lr)| nets.kpart(l, lr).1)
                        .collect();
                    named.sort_by_key(|x| x.offset);
                    let mut at = r.offset;
                    for x in named.iter().chain([&Range::new(r.end(), 0)]) {
                        let to = x.offset.min(r.end());
                        if to > at {
                            b.driver_spare(id, s.slice(at, to - at));
                        }
                        at = at.max(x.end());
                    }
                }
                ds.extend(std::iter::repeat_n(id, j - i));
                i = j;
            }
            let mut own = ds.clone();
            own.dedup();
            // A plain signal copy runs in the kernel when no one observes its activations
            // (statement counters, a debugger, foreign callbacks).
            // `--two-state`: not in its scope, where the lowered code maps what it reads, unless
            // it reads only leaves that hold `0` and `1` (`two_ok`) and its literals are `0` and
            // `1`: then the kernel computes what the lowered code would.
            let observed = !(cfg.edge_triggers && counters_off);
            let native = !observed && !self.two_in(p.scope);
            let leaf_ok = |l: crate::LeafId| self.two_ok.get(l.index()) == Some(&true);
            let clean = |src: &[(crate::LeafId, Range)]| src.iter().all(|(l, _)| leaf_ok(*l));
            let src_ok = |x: &crate::ProcSrc| match x {
                crate::ProcSrc::Sig(l, _) => leaf_ok(*l),
                crate::ProcSrc::Lit(v) => (v.iter())
                    .all(|c| matches!(c, yavs_logic::StdULogic::Zero | yavs_logic::StdULogic::One)),
            };
            // A set of codes (`= c`, `??`: few codes; `/= c`: all but one) whose answer on `0` and
            // `1` does not change when its `'L'` and `'H'` read as `0` and `1` (A65).
            let mask_ok = |m: u16| {
                let (lo, hl) = (m >> 2 & 3, m >> 6 & 3);
                (if m.count_ones() > 4 { lo & hl } else { lo | hl }) == lo
            };
            let opnd_ok = |o: &crate::ProcOpnd| match o {
                crate::ProcOpnd::Src(x) => src_ok(x),
                crate::ProcOpnd::Node(_) => true,
            };
            let two_native = !observed && self.two_in(p.scope);
            let copy = (p.copy.as_ref())
                .filter(|src| native || two_native && clean(src))
                .and_then(|src| {
                    (src.iter().zip(p.lsps.first()?))
                        .map(|(&(sl, sr), &(k, dl, dr))| {
                            let src = nets.kref(sl, sr);
                            let d = ds[p.drivers.iter().position(|&x| x == k)?];
                            Some((src, d, nets.kpart(dl, dr).1))
                        })
                        .collect::<Option<Vec<_>>>()
                });
            // So does a clock generator `x <= not x after T;`.
            let toggle = p.toggle.filter(|_| native).and_then(|t| {
                let time = yavs_kernel::Time::from_vhdl(t.delay).ok()?;
                let k = p.lsps.first()?.first()?.0;
                let d = *ds.get(p.drivers.iter().position(|&x| x == k)?)?;
                let mode = if t.transport {
                    yavs_kernel::DelayMode::Transport
                } else {
                    yavs_kernel::DelayMode::INERTIAL
                };
                let (sig, elem) = nets.kelem(t.leaf, t.elem);
                Some(yavs_kernel::ToggleProcess::new(sig, elem, d, time, mode))
            });
            // And a one-operator gate `y <= a and b;` (a toggle `x <= not x after T` is both).
            let src = |x: &crate::ProcSrc| match x {
                crate::ProcSrc::Sig(l, r) => yavs_kernel::Src::Sig(nets.kref(*l, *r)),
                crate::ProcSrc::Lit(v) => yavs_kernel::Src::Lit(yavs_kernel::Lit::new(v)),
            };
            let mode = |transport| {
                if transport {
                    yavs_kernel::DelayMode::Transport
                } else {
                    yavs_kernel::DelayMode::INERTIAL
                }
            };
            let gate = p
                .gate
                .as_ref()
                .filter(|g| {
                    (native || two_native && src_ok(&g.a) && src_ok(&g.b)) && toggle.is_none()
                })
                .and_then(|g| {
                    let time = yavs_kernel::Time::from_vhdl(g.delay).ok()?;
                    let (k, dl, dr) = *p.lsps.first()?.first()?;
                    let d = *ds.get(p.drivers.iter().position(|&x| x == k)?)?;
                    Some(yavs_kernel::GateProcess::new(
                        g.gate,
                        src(&g.a),
                        src(&g.b),
                        g.len,
                        d,
                        nets.kpart(dl, dr).1,
                        time,
                        mode(g.transport),
                    ))
                });
            // And a conditional `y <= a when c else b;`.
            let mux_ok = |m: &crate::ProcMux| {
                let cond = match &m.cond {
                    crate::ProcCond::Mask((l, _), mask) => leaf_ok(*l) && mask_ok(*mask),
                    crate::ProcCond::Eq { a, b, .. } => src_ok(a) && src_ok(b),
                };
                cond && m.srcs.iter().flatten().all(src_ok)
            };
            let mux = (p.mux.as_ref())
                .filter(|m| native || two_native && mux_ok(m))
                .and_then(|m| {
                    let delay = |t| yavs_kernel::Time::from_vhdl(t).ok();
                    let parts = (p.lsps.first()?.iter().enumerate())
                        .map(|(i, &(k, dl, dr))| {
                            Some(yavs_kernel::MuxPart {
                                elem: nets.leaf(dl).ty.elem,
                                arms: [src(m.srcs[0].get(i)?), src(m.srcs[1].get(i)?)],
                                driver: *ds.get(p.drivers.iter().position(|&x| x == k)?)?,
                                dst: nets.kpart(dl, dr).1,
                            })
                        })
                        .collect::<Option<Vec<_>>>()?;
                    let cond = match &m.cond {
                        crate::ProcCond::Mask((l, r), mask) => yavs_kernel::Cond::Mask {
                            sig: nets.kref(*l, *r),
                            mask: *mask,
                        },
                        crate::ProcCond::Eq { a, b, len, ne } => yavs_kernel::Cond::Eq {
                            a: src(a),
                            b: src(b),
                            len: *len,
                            ne: *ne,
                        },
                    };
                    Some(yavs_kernel::MuxProcess::new(
                        cond,
                        parts,
                        [delay(m.delay[0])?, delay(m.delay[1])?],
                        mode(m.transport),
                    ))
                });
            // And an expression tree or a chain of conditional arms.
            let prog_ok = |g: &crate::ProcProg| {
                (g.nodes.iter()).all(|n| match &n.op {
                    crate::ProcOp::Gate(_, a, b) => opnd_ok(a) && opnd_ok(b),
                    crate::ProcOp::Mask(l, _, m) => leaf_ok(*l) && mask_ok(*m),
                    crate::ProcOp::Bytes(l, ..) => leaf_ok(*l),
                }) && (g.arms.iter()).all(|a| a.cond.iter().chain(&a.vals).all(opnd_ok))
            };
            let prog = (p.prog.as_ref())
                .filter(|g| native || two_native && prog_ok(g))
                .and_then(|g| {
                    let delay = |t| yavs_kernel::Time::from_vhdl(t).ok();
                    let opnd = |o: &crate::ProcOpnd| match o {
                        crate::ProcOpnd::Src(x) => yavs_kernel::Opnd::Src(src(x)),
                        crate::ProcOpnd::Node(i) => yavs_kernel::Opnd::Node(*i),
                    };
                    let nodes = (g.nodes.iter())
                        .map(|n| yavs_kernel::ProgNode {
                            op: match &n.op {
                                crate::ProcOp::Gate(gate, a, b) => {
                                    yavs_kernel::ProgOp::Gate(*gate, opnd(a), opnd(b))
                                }
                                crate::ProcOp::Mask(l, r, mask) => {
                                    yavs_kernel::ProgOp::Mask(nets.kref(*l, *r), *mask)
                                }
                                crate::ProcOp::Bytes(l, r, bytes, ne) => {
                                    yavs_kernel::ProgOp::Bytes(
                                        nets.kref(*l, *r),
                                        bytes.clone(),
                                        *ne,
                                    )
                                }
                            },
                            len: n.len,
                        })
                        .collect();
                    let arms = (g.arms.iter())
                        .map(|a| {
                            Some(yavs_kernel::ProgArm {
                                cond: a.cond.as_ref().map(opnd),
                                cond_nodes: a.cond_nodes.clone(),
                                vals: a.vals.iter().map(opnd).collect(),
                                val_nodes: a.val_nodes.clone(),
                                delay: delay(a.delay)?,
                            })
                        })
                        .collect::<Option<Vec<_>>>()?;
                    let parts = (p.lsps.first()?.iter())
                        .map(|&(k, dl, dr)| {
                            Some(yavs_kernel::ProgPart {
                                elem: nets.leaf(dl).ty.elem,
                                driver: *ds.get(p.drivers.iter().position(|&x| x == k)?)?,
                                dst: nets.kpart(dl, dr).1,
                            })
                        })
                        .collect::<Option<Vec<_>>>()?;
                    Some(yavs_kernel::ProgProcess::new(
                        nodes,
                        arms,
                        parts,
                        mode(g.transport),
                    ))
                });
            let proc: Box<dyn Process> = match (copy, toggle, gate, mux) {
                (Some(parts), ..) => Box::new(yavs_kernel::CopyProcess::new(parts)),
                (None, Some(t), ..) => Box::new(t),
                (None, None, Some(g), _) => Box::new(g),
                (None, None, None, Some(m)) => Box::new(m),
                (None, None, None, None) => match prog {
                    Some(g) => Box::new(match prog_table() {
                        ProgTable::On => g,
                        ProgTable::Off => g.without_table(),
                        ProgTable::Check => g.checked(),
                    }),
                    None => make(p, &ds)?,
                },
            };
            let proc_waits = proc.several_waits();
            let name = self.hier.dotted_in(p.scope, Case::Lrm);
            if let (Some(ir), Some(f)) = (&self.ir, proc.entry_func()) {
                ir.program.note_label(yavs_ir::FuncId(f), &name);
            }
            let pid = b.process_boxed(
                &name,
                ProcFlags {
                    postponed: p.postponed,
                    serial: false,
                    several_waits: false,
                    concurrent_call: false,
                },
                &own,
                proc,
            );
            if p.what.is_some() {
                b.process_label(pid, self.proc_label(p));
            }
            if let Some(reads) = &p.guard {
                let r: Vec<_> = reads.iter().map(|&(l, r)| nets.kpart(l, r)).collect();
                b.guard_process(pid, &r);
            }
            if p.guard_init {
                b.guard_init(pid);
            }
            let trigger = p.trigger.filter(|t| !t.wait || !proc_waits);
            if let Some(t) = trigger {
                let (signal, elem) = nets.kelem(t.leaf, t.elem);
                b.edge_trigger(
                    pid,
                    EdgeTrigger {
                        signal,
                        elem,
                        rising: t.rising,
                        legacy: t.legacy,
                        reset: t.reset.map(|(l, e, c)| {
                            let (s, e) = nets.kelem(l, e);
                            (s, e, c)
                        }),
                    },
                );
            }
            if let Some(e) = p.edges.as_ref().filter(|e| !e.wait || !proc_waits) {
                let mut edges: Vec<_> = (e.edges.iter())
                    .map(|&(l, el, k)| {
                        let (s, el) = nets.kelem(l, el);
                        (s, el, k)
                    })
                    .collect();
                edges.sort_unstable_by_key(|e| (e.0.0, e.1, e.2));
                edges.dedup();
                // Ports joined into one net: two edges of one element need every event.
                if edges
                    .windows(2)
                    .all(|w| (w[0].0, w[0].1) != (w[1].0, w[1].1))
                {
                    b.edge_waits(pid, &edges);
                }
            }
            // A pure process: the kernel may skip a wake no input had an event for (a clocked one
            // only when its edge trigger stands).
            if let Some(reads) = p
                .idle
                .as_ref()
                .filter(|_| p.trigger.is_none() || trigger.is_some())
            {
                let r: Vec<_> = reads
                    .iter()
                    .map(|r| yavs_kernel::IdleRead {
                        signal: nets.signal_of(r.leaf),
                        range: nets.kpart(r.leaf, r.range).1,
                        guard: r.guard.as_ref().map(|alts| {
                            (alts.iter())
                                .map(|conj| {
                                    (conj.iter())
                                        .map(|l| {
                                            let (signal, elem) = nets.kelem(l.leaf, l.elem);
                                            yavs_kernel::IdleLit {
                                                signal,
                                                elem,
                                                code: l.code,
                                                eq: l.eq,
                                            }
                                        })
                                        .collect()
                                })
                                .collect()
                        }),
                    })
                    .collect();
                b.idle_skip_guarded(pid, r);
            }
        }
        // The processes of foreign architectures' models: drivers only (#330).
        for p in &self.ext_procs {
            let ds: Vec<DriverId> = p.drivers.iter().map(|&d| b.driver(d)).collect();
            (p.built)(&ds);
            let idle = |_: &mut yavs_kernel::Ctx<'_>| Ok(());
            b.process(&p.name, ProcFlags::default(), &ds, idle);
        }
        // The cycle region, after every other process (`yavs-cycle`). The drivers of its members
        // on adjacent elements of one kernel signal are one kernel driver: the region exports
        // each as one value. A driver with an initial value of its own keeps its own.
        if let Some(r) = &self.region {
            let mut parts: Vec<(yavs_kernel::SignalId, Range, usize)> = (r.members.iter())
                .flat_map(|&pi| self.procs[pi].drivers.iter())
                .map(|&d| {
                    let (s, rr) = nets.kpart(nets.drivers[d].leaf, nets.drivers[d].range);
                    (s, rr, d)
                })
                .collect();
            parts.sort_unstable_by_key(|&(s, rr, _)| (s.0, rr.offset));
            let mut i = 0;
            while i < parts.len() {
                let (s, mut rr, d0) = parts[i];
                let mut j = i + 1;
                while let Some(&(t, q, d)) = parts.get(j)
                    && nets.drivers[d0].init.is_none()
                    && nets.drivers[d].init.is_none()
                    && t == s
                    && q.offset == rr.offset + rr.len
                {
                    rr.len += q.len;
                    j += 1;
                }
                let id = b.driver(s.slice(rr.offset, rr.len));
                if let Some(v) = &nets.drivers[d0].init {
                    b.driver_init(id, v);
                }
                region_ds.extend(parts[i..j].iter().map(|&(_, _, d)| crate::RegionDriver {
                    decl: d,
                    driver: id,
                    signal: s,
                    range: rr,
                }));
                i = j;
            }
            let mut own: Vec<DriverId> = region_ds.iter().map(|d| d.driver).collect();
            own.sort_unstable_by_key(|d| d.0);
            own.dedup();
            let proc = (r.make)(&region_ds)?;
            let pid = b.process_boxed(&r.name, ProcFlags::default(), &own, proc);
            if let Some(t) = r.trigger {
                b.edge_trigger(pid, t);
            }
        }
        let mut sim = b.build(cfg)?;
        // Hang and loop reports name the fields of a pack, not the pack.
        for (k, &(a, z)) in nets.packs.iter().enumerate() {
            if z.0 > a.0 + 1 {
                let parts = (a.0..z.0)
                    .map(|l| {
                        let l = crate::LeafId(l);
                        (
                            nets.kpart(l, Range::new(0, nets.leaf(l).ty.len)).1,
                            self.leaf_name(l),
                        )
                    })
                    .collect();
                sim.name_parts(yavs_kernel::SignalId(k as u32), parts);
            }
        }
        Ok(sim)
    }
}

/// `YAVS_PROG_TABLE`: `off` runs every kernel program node by node, `check` holds each run of a
/// program folded into a table (`yavs_kernel::ProgProcess::has_table`) against its nodes.
#[derive(Clone, Copy)]
enum ProgTable {
    On,
    Off,
    Check,
}

fn prog_table() -> ProgTable {
    static MODE: std::sync::OnceLock<ProgTable> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("YAVS_PROG_TABLE").as_deref() {
        Ok("off") => ProgTable::Off,
        Ok("check") => ProgTable::Check,
        _ => ProgTable::On,
    })
}
