//! Elaboration-time calls of functions that use package state (#77, LRM 14.4): impure
//! functions that read or update shared variables of packages (`get_logger`-style
//! registries), called from generic maps, constant and signal declarations.
//!
//! The packages with run-time objects are elaborated first (LRM 14.4.1, `init_package`), and
//! every such call runs against their state in elaboration order, so each call sees the side
//! effects of those before it. The calls are logged with their argument values; building the
//! simulation initialises the packages again and replays the log, so the processes start with
//! the same package state and `build` stays repeatable (rule 4). A replayed call that returns
//! a different value is an internal error.
//!
//! A function called for the first time is lowered into the session's program (the lowerer
//! is kept, `Lowerer::suspend`), and the runtime moves to the grown program with the package
//! state as it is (`Runtime::extend`, #383). Only `Session::undo`, a failed lowering or a
//! change of the run-time packages lower everything again, initialise the packages and replay
//! the log.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use yavs_diag::Diagnostic;
use yavs_interp::{Bindings, CallVal, InstData, Runtime, SharedState, Sources};
use yavs_ir::{FuncId, Program, TyId};
use yavs_kernel::SimError;
use yavs_lower::{FreeObj, LowerOptions, Lowerer, PackageIr};
use yavs_sem::{Db, DeclId, ExprId, UnitId};

use crate::eval::Val;
use crate::hier::ScopeId;

/// A shared variable of a region (instance, block, generate): the elaborated region that
/// declares it and its declaration.
pub(crate) type VarKey = (ScopeId, DeclId);

/// How a call is given one object of an enclosing region it reads (`Lowerer::capture_free_objects`):
/// the value of a constant or generic, or a shared variable (its object's handle).
#[derive(Clone, Debug)]
pub(crate) enum FillItem {
    Val(Val),
    Var(VarKey),
}

/// A shared variable's object, created for an elaboration-time call: `items` is what its
/// creation thunk reads.
#[derive(Clone, Debug)]
pub(crate) struct Create {
    pub(crate) key: VarKey,
    pub(crate) items: Vec<(DeclId, FillItem)>,
}

/// What a call of a function declared in a region ran with besides its arguments: the objects of
/// the region (by declaration, so that any lowering of the function can lay them out), and the
/// shared variables created for it, in order, before it ran.
#[derive(Clone, Debug, Default)]
pub(crate) struct Fill {
    pub(crate) items: Vec<(DeclId, FillItem)>,
    pub(crate) creates: Vec<Create>,
}

/// The captured objects of a lowered function (or creation thunk) and the bytes of instance
/// data it reads them from.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Needs {
    pub(crate) free: Vec<FreeObj>,
    pub(crate) size: u32,
}

/// The instance data of a call: `items` laid out as `needs` says, handles of shared variables
/// from `vars`.
pub(crate) fn inst_data(
    prog: &Program,
    needs: &Needs,
    items: &[(DeclId, FillItem)],
    vars: &HashMap<VarKey, u64>,
) -> Result<InstData, Fail> {
    let mut inst = InstData {
        data: vec![0; needs.size as usize],
        ..Default::default()
    };
    for f in &needs.free {
        let Some((_, item)) = items.iter().find(|(d, _)| *d == f.decl) else {
            return Err(Fail::Runtime(
                "internal error: no value for an object a call reads".into(),
            ));
        };
        let off = f.off as usize;
        match item {
            FillItem::Var(k) => {
                let h = vars.get(k).ok_or_else(|| {
                    Fail::Runtime("internal error: a shared variable is not created".into())
                })?;
                inst.data[off..off + 8].copy_from_slice(&h.to_le_bytes());
            }
            FillItem::Val(v) => match crate::value::encode(prog, f.ty, v) {
                Some(CallVal::Cell(c)) => {
                    let n = prog
                        .types
                        .get(f.ty)
                        .and_then(|t| t.scalar_size())
                        .unwrap_or(8) as usize;
                    inst.data[off..off + n].copy_from_slice(&c.to_le_bytes()[..n]);
                }
                Some(CallVal::Composite { data, desc }) => {
                    yavs_lower::UnitIr::write_composite(f.off, &data, &desc, &mut inst.data);
                }
                None => return Err(Fail::Unsupported("an object of this type read by a call")),
            },
        }
    }
    Ok(inst)
}

/// Run creation thunk `func` with `inst`: the handle of the new shared variable's object.
fn create_var(
    rt: &Arc<Runtime>,
    shared: &Arc<Mutex<SharedState>>,
    func: yavs_ir::FuncId,
    inst: InstData,
) -> Result<u64, Fail> {
    match yavs_interp::call_values_shared(rt.clone(), func, Arc::new(inst), &[], None, Some(shared))
        .map_err(runtime)?
    {
        Some(CallVal::Cell(h)) => Ok(h),
        _ => Err(Fail::Runtime(
            "internal error: a shared variable's thunk gave no handle".into(),
        )),
    }
}

/// A function lowered into a program, with the IR types of its parameters and result.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Sig {
    pub(crate) func: FuncId,
    pub(crate) params: Vec<TyId>,
    pub(crate) ret: Option<TyId>,
}

/// Lower function `f` (and what it calls) with `l`.
pub(crate) fn sig(l: &mut Lowerer, db: &Db, f: DeclId) -> Result<Sig, Vec<Diagnostic>> {
    let func = l.subprogram(f)?;
    let sp = db.decls[f].kind.subprogram();
    let mut params = Vec::new();
    for p in sp.map(|s| &s.params[..]).unwrap_or(&[]) {
        params.push(l.ty(db.base(p.subtype))?);
    }
    // A named return value: the result subtype's array comes last (`Evaluator::call`).
    if let Some(s) = sp
        && let yavs_sem::decl::Body::Hir { scope, .. } = &s.body
        && db.ret_names.contains_key(scope)
        && let Some(r) = s.ret
    {
        params.push(l.ty(db.base(r))?);
    }
    let ret = match sp.and_then(|s| s.ret) {
        Some(r) => Some(l.ty(db.base(r))?),
        None => None,
    };
    Ok(Sig { func, params, ret })
}

/// Why a call did not give a value.
pub(crate) enum Fail {
    /// Lowering the function failed (first diagnostic's message).
    Lower(String),
    /// A value the call cannot take or return yet.
    Unsupported(&'static str),
    /// The call failed at run time.
    Runtime(String),
}

fn runtime(e: SimError) -> Fail {
    Fail::Runtime(match &e.kind {
        yavs_kernel::ErrorKind::Runtime(m) => m.clone(),
        k => k.to_string(),
    })
}

/// Call `s` with `args`, with access to `shared` (shared variables and the shared heap).
pub(crate) fn run(
    rt: &Arc<Runtime>,
    s: &Sig,
    args: &[Val],
    shared: Option<&Arc<Mutex<SharedState>>>,
    inst: Option<InstData>,
) -> Result<Val, Fail> {
    match run_with(rt, s, args, shared, inst, None)? {
        Ran::Val(v) => Ok(v),
        Ran::Restart => Err(Fail::Runtime(
            "internal error: an untraced call restarted".into(),
        )),
    }
}

/// [`run`] without shared state, saying what the call did besides computing (`CallTrace`).
pub(crate) fn run_traced(
    rt: &mut Arc<Runtime>,
    s: &Sig,
    args: &[Val],
    inst: Option<InstData>,
) -> (Result<Val, Fail>, yavs_interp::CallTrace) {
    run_restarting(rt, s, args, None, inst, false)
}

/// [`run_traced`] against the package state `shared` (a call of the session).
fn run_traced_shared(
    rt: &mut Arc<Runtime>,
    s: &Sig,
    args: &[Val],
    shared: &Arc<Mutex<SharedState>>,
    inst: Option<InstData>,
    now_is_input: bool,
) -> (Result<Val, Fail>, yavs_interp::CallTrace) {
    run_restarting(rt, s, args, Some(shared), inst, now_is_input)
}

/// Times a call may stop to run again with the functions its loops made hot (#695): each stop
/// repeats at most the work of one budget of jumps back, and the last run does not stop.
const RESTARTS: u32 = 2;

/// A traced call. One that has only computed and whose loops outgrew the budget of lowered code
/// stops (`Ran::Restart`); the functions it listed are optimised ([`Runtime::promote_hot`], which
/// needs the runtime to itself, so no clone of `rt` outlives a run) and it runs again.
fn run_restarting(
    rt: &mut Arc<Runtime>,
    s: &Sig,
    args: &[Val],
    shared: Option<&Arc<Mutex<SharedState>>>,
    inst: Option<InstData>,
    now_is_input: bool,
) -> (Result<Val, Fail>, yavs_interp::CallTrace) {
    let mut tries = 0;
    loop {
        Runtime::promote_hot(rt);
        let _last = (tries == RESTARTS).then(yavs_ir::ElabRaw::no_restart);
        let mut t = yavs_interp::CallTrace {
            now_is_input,
            ..Default::default()
        };
        match run_with(rt, s, args, shared, inst.clone(), Some(&mut t)) {
            Ok(Ran::Restart) => {
                yavs_ir::note_restart();
                tries += 1;
            }
            Ok(Ran::Val(v)) => return (Ok(v), t),
            Err(f) => return (Err(f), t),
        }
    }
}

/// What a call ended with.
enum Ran {
    Val(Val),
    /// It stopped to run again ([`run_restarting`]).
    Restart,
}

fn run_with(
    rt: &Arc<Runtime>,
    s: &Sig,
    args: &[Val],
    shared: Option<&Arc<Mutex<SharedState>>>,
    inst: Option<InstData>,
    trace: Option<&mut yavs_interp::CallTrace>,
) -> Result<Ran, Fail> {
    let prog = rt.prog.clone();
    // A one-shot evaluation: functions run as lowered until they prove hot (`promote_hot`).
    let _raw = yavs_ir::ElabRaw::on();
    let mut cvs = Vec::with_capacity(args.len());
    for (v, &t) in args.iter().zip(&s.params) {
        let scalar = prog.types.get(t).is_some_and(|t| t.scalar_size().is_some());
        cvs.push(match v {
            // A scalar named return value's range (`Evaluator::call`): a descriptor only.
            Val::Array(a) if scalar => CallVal::Composite {
                data: Vec::new(),
                desc: crate::value::dope(&a.bounds),
            },
            _ => crate::value::encode(&prog, t, v)
                .ok_or(Fail::Unsupported("an argument value of this type"))?,
        });
    }
    let ret = s.ret.ok_or(Fail::Unsupported("not a function"))?;
    let composite = prog
        .types
        .get(ret)
        .is_some_and(|t| t.scalar_size().is_none());
    let (inst, ret_ty) = (Arc::new(inst.unwrap_or_default()), composite.then_some(ret));
    let r = match trace {
        Some(t) => {
            let now = t.now_is_input;
            let (r, tr) = yavs_interp::call_values_traced(
                rt.clone(),
                s.func,
                inst,
                &cvs,
                ret_ty,
                shared,
                now,
            );
            *t = tr;
            r
        }
        None => yavs_interp::call_values_shared(rt.clone(), s.func, inst, &cvs, ret_ty, shared),
    };
    let r = match r {
        Err(e) if yavs_interp::is_restart(&e) => return Ok(Ran::Restart),
        r => r.map_err(runtime)?.ok_or(Fail::Unsupported("no result"))?,
    };
    crate::value::decode(&prog, ret, &r)
        .map(Ran::Val)
        .ok_or(Fail::Unsupported("a result of this type"))
}

/// Where the package state after initialisation is kept (#407, stage 2 step 2): next to the lowered
/// packages (`package_lowerer`) in the stage cache, for the same packages, options and `Db`; and
/// the state of the packages of a library prefix, which every closure of it shares.
#[derive(Clone, Debug)]
pub(crate) struct InitKey {
    cache: Arc<dyn yavs_sem::StageCache>,
    extent: Vec<usize>,
    part: Vec<u8>,
    lib: Option<LibInit>,
}

/// The state of the first `packages` packages of the design: those the library prefix lowered
/// (`libstage`).
#[derive(Clone)]
struct LibInit {
    cache: Arc<dyn yavs_sem::StageCache>,
    level: usize,
    part: Vec<u8>,
    packages: usize,
    /// Bytes of the shared variables area those packages use.
    shared: u32,
}

impl std::fmt::Debug for LibInit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LibInit({} packages)", self.packages)
    }
}

impl InitKey {
    /// The key part for the state of the first `n` packages.
    fn part(&self, resolution: yavs_std::arith::TimeResolution, n: usize) -> Vec<u8> {
        let mut p = self.part.clone();
        p.push(resolution as u8);
        p.extend((n as u32).to_le_bytes());
        p
    }

    fn get(
        &self,
        resolution: yavs_std::arith::TimeResolution,
        n: usize,
    ) -> Option<yavs_diag::Buffer> {
        self.cache
            .get(&self.extent, "init", &self.part(resolution, n))
    }

    fn put(&self, resolution: yavs_std::arith::TimeResolution, n: usize, bytes: &[u8]) {
        self.cache
            .put(&self.extent, "init", &self.part(resolution, n), bytes);
    }
}

impl LibInit {
    /// The key part for the state of the first `n` packages (the session's initialisation caches
    /// them all, a simulation start those before the first with a descriptor to write).
    fn part(&self, resolution: yavs_std::arith::TimeResolution, n: usize) -> Vec<u8> {
        let mut p = self.part.clone();
        p.push(resolution as u8);
        p.extend((n as u32).to_le_bytes());
        p
    }
}

/// Initialise `packages` of `prog` in order (each sees those before it, LRM 14.4.2) with
/// `shared`, `fix` completing each package's data, and return the runtime with all of them
/// bound. With `start`, the packages' data is a copy of it instead (initialised already, by
/// the elaboration session, [`Start`]). With `cache` (and no `start`), the state the
/// initialisers of the packages before the first call and the first descriptor to write made is
/// read from the stage cache and they do not run; a cold run stores it unless they did more
/// than compute. `fix` must then change nothing the initialisers read.
/// With `calls`, the elaboration-time calls made before a package was initialised run before
/// it ([`Replay`]); the caller runs the rest with the runtime returned.
#[allow(clippy::too_many_arguments)] // ponytail: one more setting; bundle into a struct when the next one comes
pub(crate) fn init_packages(
    prog: &Arc<Program>,
    cov_counters: usize,
    packages: &[PackageIr],
    sources: &Sources,
    foreign: &[(yavs_ir::ForeignId, yavs_ffi::ForeignFn)],
    searched: &str,
    models: &[(yavs_ir::ForeignId, Arc<dyn yavs_interp::ForeignModel>)],
    shared: &Arc<Mutex<SharedState>>,
    resolution: yavs_std::arith::TimeResolution,
    revision: yavs_std::types::Revision,
    start: Option<&[InstData]>,
    cache: Option<&InitKey>,
    fix_writes: bool,
    printed: usize,
    mut calls: Option<&mut Replay>,
    mut fix: impl FnMut(&PackageIr, &mut InstData) -> Result<(), SimError>,
) -> Result<Arc<Runtime>, SimError> {
    let mut data: Vec<Arc<InstData>> = Vec::new();
    let prot_names = yavs_interp::ProtNames::default();
    let bind = |data: &Vec<Arc<InstData>>| Bindings {
        prot_names: prot_names.clone(),
        packages: data.clone(),
        sources: sources.clone(),
        foreign: foreign.to_vec(),
        models: models.to_vec(),
        searched: searched.to_string(),
        resolution,
        revision,
        cov_counters: Some(cov_counters),
        ..Default::default()
    };
    if start.is_some_and(|s| s.len() != packages.len()) {
        return Err(SimError::new(yavs_kernel::ErrorKind::Internal(
            "the elaboration session has other packages".into(),
        )));
    }
    let cache = cache.filter(|_| start.is_none() && !packages.is_empty());
    let set_printed = |st: &mut SharedState| st.set_init_printed(printed);
    if let Ok(mut s) = shared.lock() {
        set_printed(&mut s);
    }
    // The state of the packages initialised before any call, the only one a cache entry holds.
    let clean = calls.as_ref().map_or(packages.len(), |r| r.clean());
    // The descriptors `fix` writes (`fix_writes`) are read by the initialisers that follow (a
    // package array signal's bounds): the state is cached only up to the packages without any.
    let dope = |ps: &[PackageIr]| {
        fix_writes
            && ps
                .iter()
                .any(|p| p.signals.iter().any(|s| s.dope.is_some()))
    };
    // The packages before the first with a descriptor to write: their state is the same in every
    // run of the closure, also when a later package declares an array signal.
    let head = (packages.iter())
        .position(|p| dope(std::slice::from_ref(p)))
        .unwrap_or(packages.len())
        .min(clean);
    let whole = cache.filter(|_| head > 0);
    let mut first = 0;
    if let Some(k) = whole
        && let Some(bytes) = k.get(resolution, head)
        && let vars = shared.lock().map_or(0, |s| s.vars.len())
        && let Some((d, mut st)) = yavs_interp::restore_state(&bytes, head, vars)
    {
        set_printed(&mut st);
        st.replay_init_reports();
        *shared.lock().map_err(|_| {
            SimError::new(yavs_kernel::ErrorKind::Internal(
                "shared state poisoned".into(),
            ))
        })? = st;
        data = d.into_iter().map(Arc::new).collect();
        if head == packages.len() {
            return Runtime::new(prog.clone(), bind(&data));
        }
        first = head;
    }
    // The packages of the library prefix up to the first with such a signal: read back, or made
    // now and stored for the next closure.
    let lib = cache.and_then(|k| k.lib.as_ref()).and_then(|l| {
        let n = packages[..l.packages.min(packages.len())]
            .iter()
            .position(|p| dope(std::slice::from_ref(p)))
            .unwrap_or(l.packages.min(packages.len()))
            .min(clean);
        (n > 0).then_some((l, n))
    });
    if let Some((l, n)) = lib.filter(|_| first == 0)
        && let Some(bytes) =
            l.cache
                .prefix_get(l.level, crate::libstage::INIT, &l.part(resolution, n))
        && let total = shared.lock().map_or(0, |s| s.vars.len())
        && let Some((d, mut st)) =
            yavs_interp::restore_state_prefix(&bytes, n, l.shared as usize, total)
    {
        set_printed(&mut st);
        st.replay_init_reports();
        *shared.lock().map_err(|_| {
            SimError::new(yavs_kernel::ErrorKind::Internal(
                "shared state poisoned".into(),
            ))
        })? = st;
        data = d.into_iter().map(Arc::new).collect();
        first = n;
    }
    // The runtime of the last initialiser: the files the initialisers open are handed on (#834).
    let mut last: Option<Arc<Runtime>> = None;
    for (i, p) in packages.iter().enumerate().skip(first) {
        if let Some(r) = calls.as_deref_mut()
            && r.due(i)
        {
            let rt = Runtime::new(prog.clone(), bind(&data))?;
            if let Some(l) = &last {
                rt.adopt_files(l);
            }
            r.upto(&rt, shared, i)
                .map_err(|m| SimError::new(yavs_kernel::ErrorKind::Runtime(m)))?;
            last = Some(rt);
        }
        let mut d = match start {
            Some(s) => s[i].clone(),
            None => {
                let rt = Runtime::new(prog.clone(), bind(&data))?;
                if let Some(l) = &last {
                    rt.adopt_files(l);
                }
                let d = yavs_interp::init_package(
                    rt.clone(),
                    p.init,
                    p.index,
                    p.size as usize,
                    Some(shared),
                )?;
                last = Some(rt);
                d
            }
        };
        fix(p, &mut d)?;
        data.push(Arc::new(d));
        if let Some(k) = whole
            && first < head
            && data.len() == head
            && let Ok(s) = shared.lock()
        {
            match s.state_image(&data) {
                Ok(image) => k.put(resolution, head, &image),
                Err(why) => k.cache.note(&format!("no init entry: {why}")),
            }
        }
        if let Some((l, n)) = lib
            && first == 0
            && data.len() == n
            && let Ok(s) = shared.lock()
        {
            match s.state_image_prefix(&data, l.shared as usize) {
                Ok(image) => {
                    l.cache.prefix_put(
                        l.level,
                        crate::libstage::INIT,
                        &l.part(resolution, n),
                        &image,
                    );
                }
                Err(why) => l.cache.note(&format!("no library init entry: {why}")),
            }
        }
    }
    let rt = Runtime::new(prog.clone(), bind(&data))?;
    if let Some(l) = &last {
        rt.adopt_files(l);
    }
    Ok(rt)
}

/// The std/ieee revision the design runs against (INTEGER bounds, FILE_OPEN_KIND, `vhdl_version`).
pub(crate) fn revision_of(db: &Db) -> yavs_std::types::Revision {
    match db.rev {
        yavs_syntax::Std::Vhdl2019 => yavs_std::types::Revision::Vhdl2019,
        yavs_syntax::Std::Vhdl2008 => yavs_std::types::Revision::Vhdl2008,
        yavs_syntax::Std::Vhdl1993 => yavs_std::types::Revision::Vhdl1993,
    }
}

/// One call that ran with package state during elaboration, in elaboration order.
#[derive(Clone, Debug)]
pub struct Call {
    pub(crate) func: DeclId,
    /// The function's name, for messages.
    pub(crate) name: String,
    pub(crate) args: Vec<Val>,
    pub(crate) result: Val,
    /// The objects of its region it read (`None`: none).
    pub(crate) fill: Option<Fill>,
    /// A method call runs as a thunk of this expression, not as `func` (#912).
    pub(crate) expr: Option<ExprId>,
}

/// The functions lowered for running calls again: their signatures, the captured objects each
/// reads, and the thunks that create the shared variables among them.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Items {
    pub(crate) sigs: HashMap<DeclId, Sig>,
    /// By function, and by shared variable for its thunk.
    pub(crate) needs: HashMap<DeclId, Needs>,
    pub(crate) inits: HashMap<DeclId, yavs_ir::FuncId>,
    /// The thunks of method calls (`Call::expr`) and what each reads.
    pub(crate) exprs: HashMap<ExprId, (Sig, Needs)>,
}

fn fail_text(f: Fail) -> String {
    match f {
        Fail::Lower(m) | Fail::Runtime(m) => m,
        Fail::Unsupported(w) => format!("internal error: {w}"),
    }
}

/// The elaboration-time calls to run again on freshly initialised packages, in their order
/// among the packages' initialisations (#77, #873): the side effects of elaboration. Every call
/// must return what it returned during elaboration.
pub(crate) struct Replay<'a> {
    items: &'a Items,
    log: &'a [Call],
    /// Per package, in initialisation order: the calls made before it was initialised.
    before: &'a [usize],
    done: usize,
    /// The handles of the shared variables of regions the calls created, in this run.
    vars: HashMap<VarKey, u64>,
}

impl<'a> Replay<'a> {
    pub(crate) fn new(items: &'a Items, log: &'a [Call], before: &'a [usize]) -> Self {
        Replay {
            items,
            log,
            before,
            done: 0,
            vars: HashMap::new(),
        }
    }

    /// The leading packages initialised before any call: only their state may come from or go
    /// to the stage cache.
    fn clean(&self) -> usize {
        self.before.iter().take_while(|&&n| n == 0).count()
    }

    /// The calls package `i` was initialised after, if any are still to run.
    fn due(&self, i: usize) -> bool {
        self.before.get(i).is_some_and(|&n| n > self.done)
    }

    /// Run the calls up to the one package `i` (or, past the last package, the end) was
    /// initialised after.
    fn upto(
        &mut self,
        rt: &Arc<Runtime>,
        shared: &Arc<Mutex<SharedState>>,
        i: usize,
    ) -> Result<(), String> {
        let n = self
            .before
            .get(i)
            .map_or(self.log.len(), |&n| n.min(self.log.len()));
        if n <= self.done {
            return Ok(());
        }
        // The reports of these calls were printed when they first ran (#390).
        rt.set_replay(true);
        let r = replay_calls(
            rt,
            shared,
            self.items,
            &self.log[self.done..n],
            &mut self.vars,
        );
        rt.set_replay(false);
        self.done = n;
        r
    }

    /// Run the calls left, made after every package was initialised; gives the shared
    /// variables the calls created.
    pub(crate) fn finish(
        mut self,
        rt: &Arc<Runtime>,
        shared: &Arc<Mutex<SharedState>>,
    ) -> Result<HashMap<VarKey, u64>, String> {
        self.upto(rt, shared, usize::MAX)?;
        Ok(self.vars)
    }
}

fn replay_calls(
    rt: &Arc<Runtime>,
    shared: &Arc<Mutex<SharedState>>,
    items: &Items,
    log: &[Call],
    vars: &mut HashMap<VarKey, u64>,
) -> Result<(), String> {
    for c in log {
        let name = &c.name;
        let thunk = c.expr.and_then(|e| items.exprs.get(&e));
        let s = thunk
            .map(|t| &t.0)
            .or_else(|| items.sigs.get(&c.func))
            .ok_or_else(|| format!("internal error: `{name}` is not lowered for the replay"))?;
        let mut inst = None;
        if let Some(f) = &c.fill {
            let not_lowered =
                || format!("internal error: `{name}` has no objects lowered for the replay");
            for cr in &f.creates {
                let init = items.inits.get(&cr.key.1).ok_or_else(not_lowered)?;
                let needs = items.needs.get(&cr.key.1).ok_or_else(not_lowered)?;
                let data = inst_data(&rt.prog, needs, &cr.items, vars).map_err(fail_text)?;
                let h = create_var(rt, shared, *init, data).map_err(fail_text)?;
                vars.insert(cr.key, h);
            }
            let needs = thunk
                .map(|t| &t.1)
                .or_else(|| items.needs.get(&c.func))
                .ok_or_else(not_lowered)?;
            inst = Some(inst_data(&rt.prog, needs, &f.items, vars).map_err(fail_text)?);
        }
        match run(rt, s, &c.args, Some(shared), inst) {
            Ok(v) if v == c.result => {}
            Ok(_) => {
                return Err(format!(
                    "internal error: `{name}` returned another value when its elaboration-time \
                     call was replayed"
                ));
            }
            Err(e) => return Err(fail_text(e)),
        }
    }
    Ok(())
}

/// The program and package state elaboration-time calls run against.
struct Live {
    rt: Arc<Runtime>,
    shared: Arc<Mutex<SharedState>>,
    items: Items,
    /// The shared variables of regions created so far, by their handles.
    vars: HashMap<VarKey, u64>,
    /// The lowering that made `rt.prog`, with the run-time packages it lowered, to add
    /// functions to; `None` after a failed lowering.
    lowerer: Option<(yavs_lower::Suspended, Vec<UnitId>)>,
    shared_size: u32,
    /// The library prefix the program starts with (`libstage`).
    lib: Option<crate::libstage::LibUse>,
    /// How `rt.prog` was lowered, in order ([`Copies`]): the digest after each step and the
    /// functions the step added. Empty when the copies are not kept.
    steps: Vec<(u64, u32, u32)>,
}

/// The optimised copies the elaboration-time calls of earlier runs of the closure made (stage
/// entry `sopt`), by a digest of the session's program after the step that lowered their
/// functions: the requests of every step from the packages on (a rebuild's packages and functions,
/// then each function or package constant asked for), the size of the `Db` at each, and the
/// sizes of the program's tables after it. The same requests on the same analysis give the same
/// program, ids and all (what the `low` and `ir` entries rely on), so a copy is the one this run's
/// optimiser would make: it reads only the function, the flags and kinds of its callees and the
/// tables (`YAVS_SOPT_CHECK` holds a run to that). Nothing in a closure's first run.
#[derive(Default)]
struct Copies {
    /// Read at the first step: `None` before, then the entry (empty when there is none).
    entry: Option<Option<CopiesEntry>>,
}

struct CopiesEntry {
    cache: Arc<dyn yavs_sem::StageCache>,
    extent: Vec<usize>,
    steps: HashMap<u64, Vec<yavs_ir::OptCopy>>,
}

/// The stage entry kind of [`Copies`].
pub(crate) const COPIES: &str = "sopt";

/// `YAVS_SOPT_CHECK` (not empty and not `0`): the stored copies of [`Copies`] are not used; the
/// run optimises as without them, and a copy it makes that differs from the stored one is an
/// internal error.
fn copies_check() -> bool {
    static CHECK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CHECK.get_or_init(|| std::env::var("YAVS_SOPT_CHECK").is_ok_and(|v| !v.is_empty() && v != "0"))
}

/// An entry of [`Copies`] over this size keeps only the steps of the run that writes it.
const COPIES_MAX: usize = 8 << 20;

impl Copies {
    fn entry(&mut self, db: &Db) -> Option<&CopiesEntry> {
        self.entry
            .get_or_insert_with(|| {
                // A closure's first run keeps nothing of its own.
                let cache = db.stages().filter(|c| c.small())?.clone();
                let extent = db.stage_extent();
                let steps: Vec<(u64, Vec<yavs_ir::OptCopy>)> = cache
                    .get(&extent, COPIES, &[])
                    .and_then(|b| yavs_diag::sharing(&b, || postcard::from_bytes(&b).ok()))
                    .unwrap_or_default();
                Some(CopiesEntry {
                    cache,
                    extent,
                    steps: steps.into_iter().collect(),
                })
            })
            .as_ref()
    }

    /// Record a step of `prog` (the functions from `lo` on) in `steps`, the digest going on from
    /// `seed`, and hand the program the stored copies of its functions. A step after one that was
    /// not recorded is not either.
    fn step(
        &mut self,
        db: &Db,
        steps: &mut Vec<(u64, u32, u32)>,
        seed: u64,
        lo: usize,
        prog: &Program,
    ) -> (u64, usize) {
        if (steps.is_empty() && lo > 0) || self.entry(db).is_none() {
            return (0, 0);
        }
        let d = {
            use std::hash::{Hash, Hasher};
            let p = prog;
            let mut h = std::hash::DefaultHasher::new();
            (
                seed,
                lo,
                p.funcs.len(),
                p.types.len(),
                p.consts.len(),
                p.natives.len(),
                p.foreign.len(),
                p.checks.len(),
                p.cases.len(),
                p.stmts.len(),
                p.reflect.len(),
            )
                .hash(&mut h);
            h.finish()
        };
        steps.push((d, lo as u32, prog.funcs.len() as u32));
        if let Some(c) = self.entry(db).and_then(|e| e.steps.get(&d))
            && !copies_check()
        {
            prog.load_optimized(c.clone());
            return (d, c.len());
        }
        (d, 0)
    }

    /// Whether the calls made a copy the entry lacks (`learn` would write it): the next run's
    /// program takes other copies.
    fn fresh(&self, live: &Live) -> bool {
        let Some(Some(e)) = &self.entry else {
            return false;
        };
        let mut fresh = false;
        let lib = live.lib.as_ref().map_or(0, |u| u.funcs);
        live.rt.prog.export_made(|f| {
            let i = live.steps.partition_point(|&(_, lo, _)| lo <= f.0);
            if let Some(&(d, _, hi)) = i.checked_sub(1).and_then(|i| live.steps.get(i))
                && f.0 < hi
                && f.0 as usize >= lib
                && !e
                    .steps
                    .get(&d)
                    .is_some_and(|v| v.iter().any(|c| c.func.0 == f.0))
            {
                fresh = true;
            }
            false
        });
        fresh
    }

    /// Store the copies the calls made that the entry lacks, with those it holds.
    fn learn(&mut self, live: &Live) {
        let Some(Some(e)) = &self.entry else { return };
        // The steps of one program follow each other: ordered by their first function.
        let at = |f: u32| {
            let i = live.steps.partition_point(|&(_, lo, _)| lo <= f);
            let &(d, _, hi) = live.steps.get(i.checked_sub(1)?)?;
            (f < hi).then_some(d)
        };
        let stored = |d: u64, f: u32| e.steps.get(&d)?.iter().find(|c| c.func.0 == f);
        let had = |d: u64, f: u32| stored(d, f).is_some();
        if copies_check() {
            for c in live
                .rt
                .prog
                .export_made(|f| at(f.0).is_some_and(|d| had(d, f.0)))
            {
                let s = at(c.func.0).and_then(|d| stored(d, c.func.0));
                assert!(
                    s.is_some_and(|s| s.bytes.get() == c.bytes.get()),
                    "internal error: the stored optimised copy of function {} of an \
                     elaboration-time call is not the one the optimiser makes; this is a bug in yavs",
                    c.func.0
                );
            }
        }
        let mut new = std::collections::HashSet::new();
        // The library's own functions are kept with the library (`libopt`).
        let lib = live.lib.as_ref().map_or(0, |u| u.funcs);
        live.rt.prog.export_made(|f| {
            if let Some(d) = at(f.0)
                && f.0 as usize >= lib
                && !had(d, f.0)
            {
                new.insert(f.0);
            }
            false
        });
        if new.is_empty() {
            return;
        }
        let mut steps = e.steps.clone();
        for c in live.rt.prog.export_made(|f| new.contains(&f.0)) {
            if let Some(d) = at(c.func.0) {
                steps.entry(d).or_default().push(c);
            }
        }
        let mut all: Vec<(u64, Vec<yavs_ir::OptCopy>)> = steps.into_iter().collect();
        let size = |all: &[(u64, Vec<yavs_ir::OptCopy>)]| -> usize {
            all.iter()
                .flat_map(|(_, v)| v.iter().map(|c| c.bytes.len()))
                .sum()
        };
        if size(&all) > COPIES_MAX {
            all.retain(|(d, _)| live.steps.iter().any(|s| s.0 == *d));
        }
        all.sort_unstable_by_key(|(d, _)| *d);
        for (_, v) in &mut all {
            v.sort_unstable_by_key(|c| c.func.0);
        }
        if let Ok(b) = postcard::to_stdvec(&all) {
            e.cache.put(&e.extent, COPIES, &[], &b);
        }
    }
}

/// The package state elaboration left, for the simulation to start from instead of
/// initialising the packages again and replaying the calls: its program extends the
/// session's (`lowerer`), so the data is valid there.
pub(crate) struct Start {
    pub(crate) lowerer: yavs_lower::Suspended,
    pub(crate) pkgs: Vec<UnitId>,
    /// What the session lowered after the packages, in order (`Session::lowered`): with the
    /// packages, it says what `lowerer`'s program holds.
    pub(crate) lowered: Vec<(DeclId, bool)>,
    /// Whether it lowered anything for the objects of regions: its program then differs from
    /// what the same requests give a fresh lowering (no lowering key).
    pub(crate) captured: bool,
    pub(crate) state: Arc<StartState>,
    /// The library prefix the program starts with (`libstage`).
    pub(crate) lib: Option<crate::libstage::LibUse>,
}

/// [`Start`]'s state, copied by every build.
pub struct StartState {
    pub(crate) data: Vec<InstData>,
    pub(crate) shared: SharedState,
    /// The session's runtime, for its VHDL assert state.
    pub(crate) rt: Arc<Runtime>,
    /// The shared variables of regions the calls created: their handles in `shared`.
    pub(crate) vars: Vec<(VarKey, u64)>,
}

/// Package state during elaboration and the calls made with it.
#[derive(Default)]
pub(crate) struct Session {
    pub(crate) log: Vec<Call>,
    /// What is lowered after the packages, in order: functions, and package constants and
    /// package type bounds read from the package data (`true`).
    lowered: Vec<(DeclId, bool)>,
    /// The shared variables of regions whose creation thunks were lowered after those, in order.
    inits: Vec<DeclId>,
    /// The method calls lowered as thunks, in order.
    exprs: Vec<ExprId>,
    live: Option<Live>,
    /// A call failed after it may have changed the package state.
    dirty: bool,
    /// The size of the `Db` `order` was last extended for (it only grows: instantiation, units
    /// loaded on demand).
    packages: Option<(usize, usize, usize)>,
    /// The run-time packages in the order they are initialised, each with the number of logged
    /// calls made before it (#873): a package loaded during elaboration is initialised after
    /// the calls made so far, and a rebuild or the simulation's replay keeps that order.
    pub(crate) order: Vec<(UnitId, usize)>,
    /// The reports package initialisation has printed so far: a later initialisation of the
    /// same packages in the same order does not print them again (#874).
    pub(crate) init_printed: usize,
    /// Shared variables of regions created for the call being prepared; the next logged call
    /// takes them.
    pending: Vec<Create>,
    /// Optimised copies from earlier runs of the closure.
    copies: Copies,
    /// The calls as steps of a session earlier runs may have stored (`srep`).
    trail: crate::srep::Trail,
    /// The logged calls taken from the stored steps and not run yet, and whether each would
    /// have run traced.
    replayed: Vec<(usize, bool)>,
}

impl Session {
    /// Call `f` with `args` against the package state, and log the call.
    ///
    /// With `trace`, the call also says what it did besides computing (`CallTrace`).
    pub(crate) fn call(
        &mut self,
        db: &Db,
        f: DeclId,
        args: Vec<Val>,
        trace: Option<&mut yavs_interp::CallTrace>,
    ) -> Result<Val, Fail> {
        let step = self.step(db, f, &args);
        if self.trail.replaying() {
            // Lowered in order as when it runs: the program, its ids and the copies it takes
            // are the storing run's.
            self.ensure(db, f, false)?;
            if self.trail.replaying() {
                let v = self.trail.stored(step).or_else(|| {
                    // Another configuration's run may be making the steps from here.
                    self.trail
                        .wait_for(step)
                        .then(|| self.trail.stored(step))
                        .flatten()
                });
                if let Some(v) = v {
                    let traced = trace.is_some() || self.trail.recording();
                    if let Some(t) = trace {
                        // Not kept by the call cache: its reports were not traced.
                        t.tainted = Some("its result was replayed".into());
                    }
                    self.trail.took(step, &v, true);
                    self.replayed.push((self.log.len(), traced));
                    self.push_call(db, f, args, v.clone());
                    return Ok(v);
                }
                self.materialise()?;
            }
        }
        let recording = self.trail.recording();
        let mut own = yavs_interp::CallTrace {
            now_is_input: crate::srep::now_is_input(),
            ..Default::default()
        };
        let given = trace.is_some();
        let t = trace.unwrap_or(&mut own);
        let r = self.run(
            db,
            f,
            false,
            &args,
            None,
            (given || recording).then_some(&mut *t),
        );
        let result = match r {
            Ok(v) => v,
            Err(e) => {
                self.trail.spoil("a call failed");
                return Err(e);
            }
        };
        if !(given || recording) {
            self.trail.spoil("a call ran untraced");
        } else if let Some(why) = &t.tainted {
            self.trail.spoil(format!(
                "`{}` did more than compute: {why}",
                db.decls[f].name
            ));
        } else if !t.reports.is_empty() {
            self.trail.spoil("a call reported");
        }
        self.trail.took(step, &result, false);
        self.push_call(db, f, args, result.clone());
        Ok(result)
    }

    fn push_call(&mut self, db: &Db, f: DeclId, args: Vec<Val>, result: Val) {
        self.log.push(Call {
            func: f,
            name: db.decls[f].name.to_string(),
            args,
            result,
            fill: None,
            expr: None,
        });
    }

    /// The digest of the next call, `f` with `args`, as a step of the session.
    fn step(&mut self, db: &Db, f: DeclId, args: &[Val]) -> u64 {
        if self.log.is_empty() && (self.dirty || !self.pending.is_empty()) {
            // Only a session of plain calls from its first call is replayed.
            self.trail.spoil("the session started otherwise");
        }
        self.trail.next(
            db,
            || {
                use std::hash::{Hash, Hasher};
                let mut h = std::hash::DefaultHasher::new();
                ("srep", 1u32, db.extent()).hash(&mut h);
                h.finish()
            },
            f,
            args,
        )
    }

    /// Something other than a plain call reads or changes the package state: the logged calls
    /// run first, and the session is not stored.
    fn leave(&mut self, why: &'static str) -> Result<(), Fail> {
        self.trail.spoil(why);
        self.materialise()?;
        self.trail.run();
        Ok(())
    }

    /// At the end of elaboration: the state after a replayed session (from the stored end
    /// state, else by running the calls), or the session stored when nothing spoilt it.
    fn end_trail(&mut self) {
        self.end_trail_inner();
        self.trail.release();
    }

    fn end_trail_inner(&mut self) {
        // Every step known but not this end state (other stored copies): stored below.
        if self.trail.replaying() && (self.restore_end() || self.materialise().is_err()) {
            return;
        }
        if self.dirty || !self.pending.is_empty() {
            self.trail.spoil("a call failed");
        }
        let Some(live) = self.live.as_ref() else {
            return;
        };
        if live.lib.is_some() {
            self.trail.spoil("the program starts with a library prefix");
        }
        if !live.vars.is_empty() {
            self.trail.spoil("a shared variable of a region");
        }
        if live.rt.files_touched() {
            self.trail.spoil("a file was opened");
        }
        if self.copies.fresh(live) {
            // The next run takes other copies, and so leaves another state: stored then.
            self.trail
                .spoil("the optimised copies of the calls are not stored yet");
        }
        let prog = self.requests();
        let trail = &mut self.trail;
        trail.store(prog, || {
            let s = live.shared.lock().map_err(|_| "poisoned".to_string())?;
            s.state_image(live.rt.package_data())
        });
    }

    /// A digest of what the session's program was asked for after its packages.
    fn requests(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::hash::DefaultHasher::new();
        let ids = |v: &[(DeclId, bool)]| -> Vec<(usize, bool)> {
            v.iter()
                .map(|&(d, c)| (yavs_sem::Id::index(d), c))
                .collect()
        };
        (
            ids(&self.lowered),
            self.inits.len(),
            self.exprs.len(),
            self.order
                .iter()
                .map(|&(u, n)| (yavs_sem::Id::index(u), n))
                .collect::<Vec<_>>(),
        )
            .hash(&mut h);
        h.finish()
    }

    /// Take the stored state after the session's calls; false when there is none or it does
    /// not fit.
    fn restore_end(&mut self) -> bool {
        let Some(bytes) = self.trail.end(self.requests()) else {
            return false;
        };
        let Some(live) = self.live.as_mut() else {
            return false;
        };
        let Ok(mut sh) = live.shared.lock() else {
            return false;
        };
        let n = live.rt.package_data().len();
        let Some((data, mut st)) = yavs_interp::restore_state(&bytes, n, sh.vars.len()) else {
            return false;
        };
        let Some(rt) = Arc::get_mut(&mut live.rt) else {
            return false;
        };
        st.set_init_printed(sh.init_printed());
        rt.set_package_data(data.into_iter().map(Arc::new).collect());
        *sh = st;
        drop(sh);
        self.trail.restored();
        true
    }

    /// Run the logged calls that were replayed, on the package state they would have changed.
    fn materialise(&mut self) -> Result<(), Fail> {
        if !self.trail.replaying() {
            return Ok(());
        }
        self.trail.run();
        let replayed = std::mem::take(&mut self.replayed);
        let Some(live) = self.live.as_mut() else {
            // The next lowering rebuilds the state and runs the log.
            return Ok(());
        };
        // As `Session::run` ran them: the functions made hot before each call, traced where
        // the call would have been, so the state and the program are the ones a run that
        // made the calls has.
        for (i, traced) in replayed {
            let c = &self.log[i];
            Runtime::promote_hot(&mut live.rt);
            let Some(s) = live.items.sigs.get(&c.func) else {
                self.live = None;
                self.dirty = true;
                return Err(Fail::Runtime(format!(
                    "internal error: `{}` is not lowered for the replay",
                    c.name
                )));
            };
            let r = if traced {
                let now = crate::srep::now_is_input();
                let (r, t) = run_traced_shared(&mut live.rt, s, &c.args, &live.shared, None, now);
                if t.tainted.is_some() || !t.reports.is_empty() {
                    self.trail.spoil("a replayed call did more than compute");
                }
                r
            } else {
                run(&live.rt, s, &c.args, Some(&live.shared), None)
            };
            match r {
                Ok(v) if v == c.result => {}
                r => {
                    let why = match r {
                        Err(f) => fail_text(f),
                        Ok(_) => format!(
                            "internal error: `{}` returned another value than its stored result",
                            c.name
                        ),
                    };
                    self.live = None;
                    self.dirty = true;
                    return Err(Fail::Runtime(why));
                }
            }
        }
        Ok(())
    }

    /// Log a call of `f` answered from the call cache, as [`Session::call`] logged it when it
    /// ran (`f` already lowered by [`Session::needs`]).
    pub(crate) fn log_hit(&mut self, db: &Db, f: DeclId, args: Vec<Val>, result: Val) {
        // A pure call changes no package state: a step like a call that ran.
        let step = self.step(db, f, &args);
        self.trail.took(step, &result, false);
        self.push_call(db, f, args, result);
    }

    /// Call `f`, declared in a region, with `args` and the objects of the region it reads
    /// (`items`, for what [`Session::needs`] returned), and log the call with the shared
    /// variables created for it.
    pub(crate) fn call_in(
        &mut self,
        db: &Db,
        f: DeclId,
        args: Vec<Val>,
        items: Vec<(DeclId, FillItem)>,
    ) -> Result<Val, Fail> {
        self.leave("a call read objects of its region")?;
        let result = self.run(db, f, false, &args, Some(&items), None)?;
        self.log.push(Call {
            func: f,
            name: db.decls[f].name.to_string(),
            args,
            result: result.clone(),
            fill: Some(Fill {
                items,
                creates: std::mem::take(&mut self.pending),
            }),
            expr: None,
        });
        Ok(result)
    }

    /// The captured objects the thunk of method call `e` reads, lowering it if needed.
    pub(crate) fn expr_needs(&mut self, db: &Db, e: ExprId) -> Result<Needs, Fail> {
        if !self
            .live
            .as_ref()
            .is_some_and(|l| l.items.exprs.contains_key(&e))
        {
            self.exprs.push(e);
            let r = self.lower_more(db, None, |l, items| {
                let t = expr_item(l, db, e)?;
                items.exprs.insert(e, t);
                Ok(())
            });
            if let Err(f) = r {
                self.exprs.pop();
                return Err(f);
            }
        }
        self.live
            .as_ref()
            .and_then(|l| l.items.exprs.get(&e))
            .map(|t| t.1.clone())
            .ok_or_else(|| Fail::Runtime("internal error: not lowered".into()))
    }

    /// Run the thunk of method call `e` of `f` with the objects it reads, and log the call.
    pub(crate) fn call_expr(
        &mut self,
        db: &Db,
        f: DeclId,
        e: ExprId,
        items: Vec<(DeclId, FillItem)>,
    ) -> Result<Val, Fail> {
        self.leave("a method or foreign call")?;
        self.expr_needs(db, e)?;
        let live = self
            .live
            .as_mut()
            .ok_or_else(|| Fail::Runtime("internal error: no package state".into()))?;
        let (s, needs) = live
            .items
            .exprs
            .get(&e)
            .ok_or_else(|| Fail::Runtime("internal error: not lowered".into()))?;
        let inst = inst_data(&live.rt.prog, needs, &items, &live.vars)?;
        let r = run(&live.rt, s, &[], Some(&live.shared), Some(inst));
        self.dirty |= r.is_err();
        let result = r?;
        self.log.push(Call {
            func: f,
            name: db.decls[f].name.to_string(),
            args: Vec::new(),
            result: result.clone(),
            fill: Some(Fill {
                items,
                creates: std::mem::take(&mut self.pending),
            }),
            expr: Some(e),
        });
        Ok(result)
    }

    /// The captured objects function `f` reads, lowering it into the session if needed.
    pub(crate) fn needs(&mut self, db: &Db, f: DeclId) -> Result<Needs, Fail> {
        self.ensure(db, f, false)?;
        self.live
            .as_ref()
            .and_then(|l| l.items.needs.get(&f))
            .cloned()
            .ok_or_else(|| Fail::Runtime("internal error: not lowered".into()))
    }

    /// The captured objects the thunk that creates shared variable `var` reads.
    pub(crate) fn init_needs(&mut self, db: &Db, var: DeclId) -> Result<Needs, Fail> {
        self.ensure_init(db, var)?;
        self.live
            .as_ref()
            .and_then(|l| l.items.needs.get(&var))
            .cloned()
            .ok_or_else(|| Fail::Runtime("internal error: not lowered".into()))
    }

    /// The handle of the object of a region's shared variable, once created.
    pub(crate) fn var(&self, key: VarKey) -> Option<u64> {
        self.live.as_ref().and_then(|l| l.vars.get(&key).copied())
    }

    /// Create the object of shared variable `key.1` of region `key.0`, its thunk reading `items`
    /// (for what [`Session::init_needs`] returned); the next logged call takes the creation.
    pub(crate) fn create_var(
        &mut self,
        db: &Db,
        key: VarKey,
        items: Vec<(DeclId, FillItem)>,
    ) -> Result<u64, Fail> {
        self.leave("a shared variable of a region")?;
        self.ensure_init(db, key.1)?;
        let live = self
            .live
            .as_mut()
            .ok_or_else(|| Fail::Runtime("internal error: no package state".into()))?;
        let init = *live
            .items
            .inits
            .get(&key.1)
            .ok_or_else(|| Fail::Runtime("internal error: not lowered".into()))?;
        let needs = live
            .items
            .needs
            .get(&key.1)
            .ok_or_else(|| Fail::Runtime("internal error: not lowered".into()))?;
        let data = inst_data(&live.rt.prog, needs, &items, &live.vars)?;
        let r = create_var(&live.rt, &live.shared, init, data);
        self.dirty |= r.is_err();
        let h = r?;
        live.vars.insert(key, h);
        self.pending.push(Create { key, items });
        Ok(h)
    }

    /// Give up the call being prepared: what it created is not logged, so the state is
    /// rebuilt from the log before the next call.
    pub(crate) fn abandon(&mut self) {
        if !self.pending.is_empty() {
            self.pending.clear();
            self.dirty = true;
        }
    }

    /// The package state at the end of elaboration, if the simulation can start from it: no
    /// call failed without being undone, the lowering can go on, no file was opened.
    pub(crate) fn finish(&mut self) -> Option<Start> {
        if self.dirty || !self.pending.is_empty() {
            return None;
        }
        self.end_trail();
        if self.dirty {
            return None;
        }
        let mut live = self.live.take()?;
        self.copies.learn(&live);
        let (mut lowerer, pkgs) = live.lowerer.take()?;
        if live.rt.files_touched() {
            return None;
        }
        // The lowering goes on from the program the runtime holds: moved over when nothing
        // else holds it (the runtime only keeps its assert state from here on), else copied.
        lowerer.restore(
            Arc::get_mut(&mut live.rt)
                .and_then(Runtime::take_program)
                .unwrap_or_else(|| (*live.rt.prog).clone()),
        );
        // What read the objects of regions was laid out for the calls, not for the design.
        let captured = !live.items.inits.is_empty()
            || !live.items.exprs.is_empty()
            || live.items.needs.values().any(|n| !n.free.is_empty());
        lowerer.forget_free_objects();
        let data = live
            .rt
            .package_data()
            .iter()
            .map(|d| (**d).clone())
            .collect();
        // Moved, not copied: the session ends here, and a copy doubled the shared heap (#409).
        let shared = std::mem::take(&mut *live.shared.lock().ok()?);
        let mut vars: Vec<_> = live.vars.iter().map(|(&k, &h)| (k, h)).collect();
        vars.sort_by_key(|&((r, d), _)| (r, yavs_sem::Id::index(d)));
        Some(Start {
            lowerer,
            pkgs,
            lowered: self.lowered.clone(),
            captured,
            state: Arc::new(StartState {
                data,
                shared,
                rt: live.rt,
                vars,
            }),
            lib: live.lib,
        })
    }

    /// The run-time packages of `db` in [`Session::order`], extended only when `db` has grown.
    fn run_time_packages(&mut self, db: &Db) -> Result<Vec<UnitId>, Fail> {
        let key = (db.units.len(), db.decls.len(), db.exprs.len());
        if self.packages != Some(key) {
            let known: Vec<UnitId> = self.order.iter().map(|&(u, _)| u).collect();
            let all =
                crate::sim::run_time_order(db, &known).map_err(|d| Fail::Runtime(d.message))?;
            let n = self.log.len();
            self.order
                .extend(all[known.len()..].iter().map(|&u| (u, n)));
            self.packages = Some(key);
        }
        Ok(self.order.iter().map(|&(u, _)| u).collect())
    }

    /// A point to return to with [`Session::undo`].
    pub(crate) fn mark(&self) -> usize {
        self.log.len()
    }

    /// Forget the calls made since `mark` when each is of a pure function with nothing of a
    /// region (they changed no package state: the live program stays, no rebuild); else
    /// [`Session::undo`].
    pub(crate) fn undo_pure(&mut self, db: &Db, mark: usize) -> Result<(), String> {
        if mark < self.log.len() {
            self.leave("calls were undone").map_err(fail_text)?;
        }
        let pure = |c: &Call| {
            c.fill.is_none()
                && c.expr.is_none()
                && matches!(
                    db.decls[c.func].kind.subprogram().map(|s| &s.kind),
                    Some(yavs_sem::decl::SubprogramKind::Function { pure: true })
                )
        };
        if !self.dirty && self.pending.is_empty() && self.log[mark..].iter().all(pure) {
            self.log.truncate(mark);
            for (_, n) in &mut self.order {
                *n = (*n).min(mark);
            }
            return Ok(());
        }
        self.undo(db, mark)
    }

    /// Undo the calls made since `mark`: the package state is rebuilt from the earlier calls.
    pub(crate) fn undo(&mut self, db: &Db, mark: usize) -> Result<(), String> {
        if self.log.len() == mark && !self.dirty && self.pending.is_empty() {
            return Ok(());
        }
        // The rebuild below runs what the log keeps.
        self.trail.spoil("calls were undone");
        self.trail.run();
        self.log.truncate(mark);
        // A package initialised after an undone call is initialised after the calls kept.
        for (_, n) in &mut self.order {
            *n = (*n).min(mark);
        }
        self.pending.clear();
        self.live = None;
        let r = self
            .run_time_packages(db)
            .and_then(|pkgs| self.rebuild(db, pkgs));
        match r {
            Ok(l) => {
                self.live = Some(l);
                self.dirty = false;
                Ok(())
            }
            Err(Fail::Lower(m) | Fail::Runtime(m)) => Err(m),
            Err(Fail::Unsupported(w)) => Err(w.into()),
        }
    }

    /// The value of package constant `d` in the package data (its initial value ran when
    /// the package was elaborated).
    ///
    /// Also while the session is replayed (`srep`): no call changes a constant or a bound, and
    /// package initialisation, which sets them, has run.
    pub(crate) fn package_const(&mut self, db: &Db, d: DeclId) -> Result<Val, Fail> {
        self.run(db, d, true, &[], None, None)
    }

    /// Bound `k` of the ranges package type or subtype `d` evaluated (`Lowerer::package_range`).
    pub(crate) fn package_range(&mut self, db: &Db, d: DeclId, k: i64) -> Result<Val, Fail> {
        self.run(db, d, true, &[Val::Int(k)], None, None)
    }

    /// Lower `d` (a function, or the reader of a package constant) into the live program, or
    /// rebuild the program with it.
    fn ensure(&mut self, db: &Db, d: DeclId, constant: bool) -> Result<(), Fail> {
        if self
            .live
            .as_ref()
            .is_some_and(|l| l.items.sigs.contains_key(&d))
        {
            return Ok(());
        }
        self.lowered.push((d, constant));
        let r = self.lower_more(db, Some((d, constant)), |l, items| {
            let (sig, needs) = item(l, db, d, constant)?;
            items.sigs.insert(d, sig);
            items.needs.insert(d, needs);
            Ok(())
        });
        if r.is_err() {
            self.lowered.pop();
        }
        r
    }

    /// [`Session::ensure`] for the creation thunk of shared variable `var`.
    fn ensure_init(&mut self, db: &Db, var: DeclId) -> Result<(), Fail> {
        if self
            .live
            .as_ref()
            .is_some_and(|l| l.items.inits.contains_key(&var))
        {
            return Ok(());
        }
        self.inits.push(var);
        let r = self.lower_more(db, None, |l, items| {
            let (func, needs) = init_item(l, var)?;
            items.inits.insert(var, func);
            items.needs.insert(var, needs);
            Ok(())
        });
        if r.is_err() {
            self.inits.pop();
        }
        r
    }

    /// Add what `lower` lowers to the live program, keeping the package state when the
    /// lowering can go on; else the program is rebuilt with `self.lowered` and `self.inits`
    /// (which the request is already part of).
    ///
    /// `request` names what is asked for (a function or package constant, [`Copies`]); `None` for
    /// a thunk, after which the program keeps no copies.
    fn lower_more(
        &mut self,
        db: &Db,
        request: Option<(DeclId, bool)>,
        lower: impl FnOnce(&mut Lowerer, &mut Items) -> Result<(), Fail>,
    ) -> Result<(), Fail> {
        // A failed call may have left the package state half changed: rebuild it then.
        let pkgs = self.run_time_packages(db)?;
        let added = match self.live.as_mut() {
            Some(live) if !self.dirty => {
                let before = live.rt.prog.funcs.len();
                let r = add(live, db, &pkgs, lower);
                if let Some(Ok(())) = r {
                    match (request, live.steps.last()) {
                        (Some((d, c)), Some(&(last, _, _))) => {
                            use std::hash::{Hash, Hasher};
                            let mut h = std::hash::DefaultHasher::new();
                            (last, yavs_sem::Id::index(d), c, db.extent()).hash(&mut h);
                            let (d, n) = self.copies.step(
                                db,
                                &mut live.steps,
                                h.finish(),
                                before,
                                &live.rt.prog,
                            );
                            self.trail.code(d, n);
                        }
                        _ => live.steps.clear(),
                    }
                }
                r
            }
            _ => None,
        };
        match added {
            Some(r) => {
                if r.is_err() {
                    // `add` may have taken the runtime's program: the state is rebuilt.
                    self.live = None;
                }
                r
            }
            None => {
                self.live = None;
                let l = self.rebuild(db, pkgs)?;
                self.live = Some(l);
                self.dirty = false;
                Ok(())
            }
        }
    }

    /// Run `d` (a function, or the reader of a package constant) against the package state,
    /// lowering it first if needed; `items`: the objects of a region it reads.
    fn run(
        &mut self,
        db: &Db,
        d: DeclId,
        constant: bool,
        args: &[Val],
        items: Option<&[(DeclId, FillItem)]>,
        trace: Option<&mut yavs_interp::CallTrace>,
    ) -> Result<Val, Fail> {
        self.ensure(db, d, constant)?;
        if let Some(live) = self.live.as_mut() {
            yavs_interp::Runtime::promote_hot(&mut live.rt);
        }
        let live = self
            .live
            .as_mut()
            .ok_or_else(|| Fail::Runtime("internal error: no package state".into()))?;
        let s = live
            .items
            .sigs
            .get(&d)
            .ok_or_else(|| Fail::Runtime("internal error: not lowered".into()))?;
        let inst = match items {
            Some(items) => {
                let needs = live
                    .items
                    .needs
                    .get(&d)
                    .ok_or_else(|| Fail::Runtime("internal error: not lowered".into()))?;
                Some(inst_data(&live.rt.prog, needs, items, &live.vars)?)
            }
            None => None,
        };
        let r = match trace {
            Some(t) => {
                let now = t.now_is_input;
                let (r, tr) = run_traced_shared(&mut live.rt, s, args, &live.shared, inst, now);
                *t = tr;
                r
            }
            None => run(&live.rt, s, args, Some(&live.shared), inst),
        };
        self.dirty |= r.is_err();
        r
    }

    /// Whether the package state is the same in every run of this closure: nothing that ran on
    /// it printed, read the environment, a clock or a file, or called foreign code.
    pub(crate) fn state_is_pure(&self) -> bool {
        self.live
            .as_ref()
            .is_some_and(|l| l.shared.lock().is_ok_and(|s| !s.is_tainted()))
    }

    /// Lower the packages `pkgs` (`order`) and `lowered`, initialise the packages and replay the
    /// log, each call after the packages initialised before it.
    fn rebuild(&mut self, db: &Db, pkgs: Vec<UnitId>) -> Result<Live, Fail> {
        // A rebuild runs the logged calls (`Replay`).
        if !self.log.is_empty() {
            self.trail.run();
            self.replayed.clear();
        }
        let lower = lower_fail;
        let (mut l, lib) = package_lowerer(db, &pkgs, LowerOptions::default()).map_err(lower)?;
        l.capture_free_objects(true);
        let init = init_key(db, &pkgs, &LowerOptions::default(), lib.as_ref());
        let mut items = Items::default();
        for &(d, constant) in &self.lowered {
            let (sig, needs) = item(&mut l, db, d, constant)?;
            items.sigs.insert(d, sig);
            items.needs.insert(d, needs);
        }
        for &v in &self.inits {
            let (func, needs) = init_item(&mut l, v)?;
            items.inits.insert(v, func);
            items.needs.insert(v, needs);
        }
        for &e in &self.exprs {
            items.exprs.insert(e, expr_item(&mut l, db, e)?);
        }
        let lw = l.snapshot_take().map_err(lower)?;
        let prog = Arc::new(lw.program);
        // The library's functions run with the copies earlier runs of the prefix made.
        if let Some(u) = &lib {
            prog.load_optimized(u.optimized());
        }
        // Optimised copies are kept for programs of functions only: a thunk reads the objects of
        // the region it was lowered for.
        let mut steps = Vec::new();
        if self.inits.is_empty() && self.exprs.is_empty() {
            use std::hash::{Hash, Hasher};
            let mut h = std::hash::DefaultHasher::new();
            let ids = |v: &mut dyn Iterator<Item = usize>| v.collect::<Vec<_>>();
            (
                ids(&mut pkgs.iter().map(|u| yavs_sem::Id::index(*u))),
                ids(&mut self
                    .lowered
                    .iter()
                    .map(|&(d, c)| 2 * yavs_sem::Id::index(d) + usize::from(c))),
                db.extent(),
                // A program on a library prefix: its lowering, ids and all.
                lib.as_ref().and_then(|u| u.identity()),
            )
                .hash(&mut h);
            let (d, n) = self.copies.step(db, &mut steps, h.finish(), 0, &prog);
            self.trail.code(d, n);
        }
        let lowerer = Some((l.suspend(), pkgs));
        let shared = Arc::new(Mutex::new(SharedState::new(vec![
            0;
            lw.shared_size as usize
        ])));
        let sources = Sources::of(&prog, &db.sources);
        let before: Vec<usize> = self.order.iter().map(|&(_, n)| n).collect();
        let mut calls = Replay::new(&items, &self.log, &before);
        // Foreign subprograms are bound for the simulation (`yavs run --load`); a call during
        // elaboration finds its function through `yavs_interp::set_foreign_binder`.
        let rt = init_packages(
            &prog,
            0,
            &lw.packages,
            &sources,
            &[],
            "",
            &[],
            &shared,
            yavs_std::arith::TimeResolution::Fs,
            revision_of(db),
            None,
            init.as_ref(),
            false,
            self.init_printed,
            Some(&mut calls),
            |_, _| Ok(()),
        )
        .map_err(runtime)?;
        if let Ok(s) = shared.lock() {
            self.init_printed = self.init_printed.max(s.init_report_count());
        }
        let vars = calls.finish(&rt, &shared).map_err(Fail::Runtime)?;
        Ok(Live {
            rt,
            shared,
            items,
            vars,
            lowerer,
            shared_size: lw.shared_size,
            lib,
            steps,
        })
    }
}

/// The smallest lowered-package image worth storing: packages that only declare constants lower to
/// almost nothing.
const MIN_IMAGE: usize = 256;

/// The part of a stage-cache key that names `packages` and the lowering options.
fn stage_part(packages: &[UnitId], opts: &LowerOptions) -> Vec<u8> {
    let mut part: Vec<u8> = packages
        .iter()
        .flat_map(|u| yavs_sem::Id::index(*u).to_le_bytes())
        .collect();
    part.push(opts.no_native_ieee as u8);
    part
}

/// Where the state of `packages` after their initialisation is cached, if `db` has a stage cache
/// and the run has no coverage counters.
pub(crate) fn init_key(
    db: &Db,
    packages: &[UnitId],
    opts: &LowerOptions,
    lib: Option<&crate::libstage::LibUse>,
) -> Option<InitKey> {
    let cache = db.stages().filter(|_| !opts.any_coverage())?;
    Some(InitKey {
        cache: cache.clone(),
        extent: db.stage_extent(),
        part: stage_part(packages, opts),
        lib: lib.map(|l| {
            let (cache, level, part) = l.init_entry();
            LibInit {
                cache,
                level,
                part,
                packages: l.packages,
                shared: l.shared,
            }
        }),
    })
}

/// A lowerer with the objects of `packages` lowered, in order: read back from the stage cache
/// (`Options::stages`, #407) when `db` has not grown since its analysis, else lowered (and
/// stored). Coverage counters are lowered every time.
pub(crate) fn package_lowerer<'a>(
    db: &'a Db,
    packages: &[UnitId],
    opts: LowerOptions,
) -> Result<(Lowerer<'a>, Option<crate::libstage::LibUse>), Vec<Diagnostic>> {
    if let Some(r) = crate::libstage::lowerer(db, packages, opts) {
        let (l, lib) = r?;
        return Ok((l, Some(lib)));
    }
    let cache = db.stages().filter(|_| !opts.any_coverage());
    let extent = db.stage_extent();
    let part = stage_part(packages, &opts);
    if let Some(c) = cache
        && let Some(bytes) = c.get(&extent, "low", &part)
        && let Some(l) = Lowerer::from_image(db, opts, &bytes)
    {
        return Ok((l, None));
    }
    let mut l = Lowerer::new(db, opts);
    for &u in packages {
        l.package(u)?;
    }
    if let Some(c) = cache
        && let Some(image) = l.image()?
        && image.len() >= MIN_IMAGE
    {
        c.put(&extent, "low", &part, &image);
    }
    Ok((l, None))
}

fn lower_fail(ds: Vec<Diagnostic>) -> Fail {
    Fail::Lower(ds.into_iter().next().map(|d| d.message).unwrap_or_default())
}

/// What `l` lowered for `f` reads of the regions' objects.
pub(crate) fn needs_of(l: &Lowerer, f: yavs_ir::FuncId) -> Needs {
    let (_, size) = l.free_objects();
    Needs {
        free: l.free_for(f),
        size,
    }
}

/// Lower function `d`, or the reader of package constant `d` or of the bounds of package type
/// or subtype `d` (`constant`), with `l`: its signature and the objects of regions it reads.
fn item(l: &mut Lowerer, db: &Db, d: DeclId, constant: bool) -> Result<(Sig, Needs), Fail> {
    // A package signal or shared variable has no value reader: only its ranges (#1174).
    let ranges = match &db.decls[d].kind {
        yavs_sem::decl::DeclKind::Type(_) | yavs_sem::decl::DeclKind::Subtype(_) => true,
        yavs_sem::decl::DeclKind::Object(o) => o.class != yavs_sem::decl::ObjClass::Constant,
        _ => false,
    };
    let sig = if !constant {
        sig(l, db, d).map_err(lower_fail)?
    } else if ranges {
        let int = db
            .well_known
            .integer
            .ok_or_else(|| Fail::Runtime("internal error: no INTEGER".into()))?;
        let int = l.ty(int).map_err(lower_fail)?;
        Sig {
            func: l.package_range(d).map_err(lower_fail)?,
            params: vec![int],
            ret: Some(int),
        }
    } else {
        let yavs_sem::decl::DeclKind::Object(o) = &db.decls[d].kind else {
            return Err(Fail::Runtime("internal error: not a constant".into()));
        };
        Sig {
            func: l.package_value(d).map_err(lower_fail)?,
            params: Vec::new(),
            ret: Some(l.ty(db.base(o.subtype)).map_err(lower_fail)?),
        }
    };
    let needs = needs_of(l, sig.func);
    Ok((sig, needs))
}

/// Lower the thunk that creates the object of shared variable `var` of a region, with `l`.
fn init_item(l: &mut Lowerer, var: DeclId) -> Result<(yavs_ir::FuncId, Needs), Fail> {
    let f = l.region_var_init(var).map_err(lower_fail)?;
    let needs = needs_of(l, f);
    Ok((f, needs))
}

/// Lower the thunk of method call `e`: no parameters, the call's value.
pub(crate) fn expr_item(l: &mut Lowerer, db: &Db, e: ExprId) -> Result<(Sig, Needs), Fail> {
    let func = l.expr_thunk(e).map_err(lower_fail)?;
    let ret = l.ty(db.base(db.exprs[e].subtype)).map_err(lower_fail)?;
    let needs = needs_of(l, func);
    let sig = Sig {
        func,
        params: Vec::new(),
        ret: Some(ret),
    };
    Ok((sig, needs))
}

/// Add what `lower` lowers to `live`'s program, keeping the package state. `None` when it
/// cannot be added and the session must be rebuilt: no lowering to resume, other run-time
/// packages, another shared variables area, or the runtime still in use.
fn add(
    live: &mut Live,
    db: &Db,
    now: &[UnitId],
    lower: impl FnOnce(&mut Lowerer, &mut Items) -> Result<(), Fail>,
) -> Option<Result<(), Fail>> {
    let (mut st, pkgs) = live.lowerer.take()?;
    if pkgs != now {
        return None;
    }
    // The program moves from the runtime to the lowerer and back, never copied. Every exit
    // below this point leaves the runtime without it: the caller drops the session's state.
    let rt = Arc::get_mut(&mut live.rt)?;
    let stmts = rt.prog.stmts.len();
    st.restore(rt.take_program()?);
    let mut l = Lowerer::resume(db, st);
    l.capture_free_objects(true);
    if let Err(e) = lower(&mut l, &mut live.items) {
        return Some(Err(e));
    }
    let lw = match l.snapshot_take() {
        Ok(lw) => lw,
        Err(ds) => return Some(Err(lower_fail(ds))),
    };
    if lw.shared_size != live.shared_size {
        return None;
    }
    if let Err(e) = rt.extend_from(Arc::new(lw.program), stmts, &db.sources) {
        return Some(Err(runtime(e)));
    }
    live.lowerer = Some((l.suspend(), pkgs));
    Some(Ok(()))
}
