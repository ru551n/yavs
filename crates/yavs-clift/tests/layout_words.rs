//! Layout words compiled code computes from a run-time descriptor (`Gen::dyn_layout`) against the
//! interpreter's: every word of a record and an array of records with run-time dimensions, over
//! edge bounds and directions (null and descending ranges, a direction the interpreter rejects,
//! sizes past 64 bits). Debug builds check each word against the layout memo as well
//! (`yavs_rt_layout_check`), and the mutants of the direction, overflow and length tests must be
//! caught.
//! Its own test binary: the mutant switch is global.
#![cfg(feature = "clift")]

use std::sync::Arc;
use std::sync::atomic::Ordering;

use yavs_diag::{FileId, Span};
use yavs_interp::{Bindings, InstData, Runtime};
use yavs_ir::*;

/// `f(a, b)`: word `k` of the layout of `rec` (or, `arr`, of an array of it) whose run-time
/// dimensions are `(a, b, dir)`, `(b, a, 1 - dir)`, `(0, a, 0) x (b, 3, 1)` and, for the array,
/// `(0, 2, dir)`.
fn prog(k: i64, arr: bool, dir: i64) -> (Program, FuncId) {
    let mut pb = ProgramBuilder::new();
    let sl = pb.ty(Ty::Enum {
        lits: "UX01ZWLH-".chars().map(|c| format!("'{c}'")).collect(),
        logic: Some(LogicKind::StdULogic),
    });
    let i32t = pb.ty(Ty::Int {
        lo: i64::from(i32::MIN),
        hi: i64::from(i32::MAX),
    });
    let i64t = pb.ty(Ty::Int {
        lo: i64::MIN,
        hi: i64::MAX,
    });
    let arr1 = |pb: &mut ProgramBuilder, elem, dims| {
        pb.ty(Ty::Array {
            elem,
            elem_desc: None,
            dims,
        })
    };
    let (slv, iv, m2) = (
        arr1(&mut pb, sl, 1),
        arr1(&mut pb, i32t, 1),
        arr1(&mut pb, i32t, 2),
    );
    let field = |name: &str, ty| Field {
        name: name.into(),
        ty,
        desc: None,
    };
    let rec = pb.ty(Ty::Record {
        fields: vec![
            field("h", sl),
            field("v", slv),
            field("n", i64t),
            field("iv", iv),
            field("m", m2),
            field("last", sl),
        ],
    });
    let recs = arr1(&mut pb, rec, 1);
    let f = pb.declare("f", FuncKind::Function, None);
    let mut fb = pb.define(f);
    let sa = fb.param("a", Width::B8, ParamClass::Value, Mode::In, None);
    let sb = fb.param("b", Width::B8, ParamClass::Value, Mode::In, None);
    fb.stmt(StmtKind::Return, Span::new(FileId(0), 0, 1));
    let (pa, pbr) = (fb.addr(AddrSpace::Frame, sa), fb.addr(AddrSpace::Frame, sb));
    let (a, b) = (fb.reg(RegTy::I64), fb.reg(RegTy::I64));
    for (dst, addr) in [(a, pa), (b, pbr)] {
        fb.emit(Inst::Load {
            dst,
            addr,
            w: Width::B8,
        });
    }
    let (z, one, three, two) = (fb.int(0), fb.int(1), fb.int(3), fb.int(2));
    let (d, nd) = (fb.int(dir), fb.int(1 - dir));
    let mut parts = vec![a, b, d, b, a, nd, z, a, z, b, three, one];
    if arr {
        parts.splice(0..0, [z, two, d]);
    }
    let size = fb.int(parts.len() as i64 * 8);
    let at = fb.reg(RegTy::Ptr);
    fb.emit(Inst::Alloc { dst: at, size });
    let parts = fb.regs(&parts);
    fb.emit(Inst::MakeDope { at, parts });
    let lay = fb.reg(RegTy::Ptr);
    fb.emit(Inst::LayoutOf {
        dst: lay,
        ty: if arr { recs } else { rec },
        desc: at,
        cache: None,
    });
    let pos = fb.int(k * 8);
    let x = fb.reg(RegTy::Ptr);
    fb.emit(Inst::Index {
        dst: x,
        base: lay,
        pos,
        stride: 1,
    });
    let v = fb.reg(RegTy::I64);
    fb.emit(Inst::Load {
        dst: v,
        addr: x,
        w: Width::B8,
    });
    fb.emit(Inst::Ret { v: Some(v) });
    fb.finish();
    (pb.finish().unwrap(), f)
}

const EDGE: [i64; 12] = [
    0,
    1,
    -1,
    3,
    63,
    64,
    65,
    i64::MAX,
    i64::MIN,
    1 << 32,
    (1 << 32) + 1,
    -(1 << 40),
];

/// Whether every word of every shape gives the same value or error text both ways; `Err` names
/// the first that does not.
fn agree() -> Result<(), String> {
    for (arr, words) in [(false, 8), (true, 4)] {
        for dir in [0, 1, 2] {
            for k in 0..words {
                let (prog, f) = prog(k, arr, dir);
                let prog = Arc::new(prog);
                let tier = Arc::new(yavs_clift::compile(&prog, usize::MAX).unwrap());
                let inst = Arc::new(InstData::default());
                for &x in &EDGE {
                    for &y in &EDGE {
                        let run = |compiled: bool| {
                            let rt = Runtime::new(prog.clone(), Bindings::default()).unwrap();
                            if compiled {
                                assert!(rt.set_tier(tier.clone()));
                            }
                            yavs_interp::call(rt, f, inst.clone(), &[x as u64, y as u64])
                                .map(|v| v.expect("a value"))
                                .map_err(|e| e.to_string())
                        };
                        let (want, got) = (run(false), run(true));
                        if want != got {
                            return Err(format!(
                                "array {arr} dir {dir} word {k} ({x}, {y}): {want:?} vs {got:?}"
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

#[test]
fn layout_words_computed_in_code_match_the_interpreter_and_mutants_fail() {
    let before = yavs_rt::rt::LAYOUT_CHECKED.load(Ordering::Relaxed);
    agree().unwrap();
    if cfg!(debug_assertions) {
        assert!(
            yavs_rt::rt::LAYOUT_CHECKED.load(Ordering::Relaxed) > before,
            "no word was computed in the code"
        );
        for m in [1, 2, 3] {
            yavs_clift::LAYOUT_MUTANT.store(m, Ordering::Relaxed);
            let r = agree();
            yavs_clift::LAYOUT_MUTANT.store(0, Ordering::Relaxed);
            assert!(r.is_err(), "mutant {m} not caught");
        }
    }
}
