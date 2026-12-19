//! A `ProgProcess` folded into a table (`ProgProcess::has_table`) assigns what the same program
//! run node by node does (`ProgProcess::without_table`), for every code of its logic inputs, the
//! values of a byte input and patterns of a vector input, with per-arm delays and both modes;
//! its check mode (`ProgProcess::checked`) finds nothing.

mod common;

use common::*;
use yavs_kernel::*;

const NONE: ProcFlags = ProcFlags {
    postponed: false,
    serial: false,
    several_waits: false,
    concurrent_call: false,
};

/// The inputs a program reads: logic elements `a`, `b`, `c`, a byte `e`, a vector `w` of 3.
#[derive(Clone, Copy)]
struct Ins {
    a: SignalId,
    b: SignalId,
    c: SignalId,
    e: SignalId,
    w: SignalId,
}

fn sig(s: SignalId) -> Opnd {
    Opnd::Src(Src::Sig(s.into()))
}

fn lit(v: &str) -> Opnd {
    Opnd::Src(Src::Lit(Lit::new(&v.parse::<LogicVec>().unwrap())))
}

fn gate(g: Gate, a: Opnd, b: Opnd, len: u32) -> ProgNode {
    ProgNode {
        op: ProgOp::Gate(g, a, b),
        len,
    }
}

fn arm(
    cond: Option<Opnd>,
    cn: std::ops::Range<u32>,
    v: Opnd,
    vn: std::ops::Range<u32>,
    ns_: u64,
) -> ProgArm {
    ProgArm {
        cond,
        cond_nodes: cn,
        vals: vec![v],
        val_nodes: vn,
        delay: ns(ns_),
    }
}

type Prog = (Vec<ProgNode>, Vec<ProgArm>, DelayMode);

/// The programs: the shapes the elaborator builds (trees of gates, tests of one element, byte
/// tests, relations of vectors, literal conditions, arms with signal values and delays).
fn progs(i: Ins) -> Vec<Prog> {
    let n = Opnd::Node;
    let inertial = DelayMode::INERTIAL;
    vec![
        // y <= b and not a;
        (
            vec![
                gate(Gate::Not, sig(i.a), sig(i.a), 1),
                gate(Gate::And, sig(i.b), n(0), 1),
            ],
            vec![arm(None, 0..0, n(1), 0..2, 0)],
            inertial,
        ),
        // y <= '1' when (a = '1' or a = 'H') and b = c else '0' after 2 ns;
        (
            vec![
                ProgNode {
                    op: ProgOp::Mask(i.a.into(), 0x88),
                    len: 1,
                },
                gate(Gate::Eq, sig(i.b), sig(i.c), 1),
                gate(Gate::And, n(0), n(1), 1),
            ],
            vec![
                arm(Some(n(2)), 0..3, lit("1"), 3..3, 0),
                arm(None, 3..3, lit("0"), 3..3, 2),
            ],
            inertial,
        ),
        // y <= a after 3 ns when e = 1 else c xor b;
        (
            vec![
                ProgNode {
                    op: ProgOp::Bytes(i.e.into(), vec![1], false),
                    len: 1,
                },
                gate(Gate::Xor, sig(i.c), sig(i.b), 1),
            ],
            vec![
                arm(Some(n(0)), 0..1, sig(i.a), 1..1, 3),
                arm(None, 1..1, n(1), 1..2, 0),
            ],
            inertial,
        ),
        // y <= not c when (w and "101") /= "001" else a nand a;
        (
            vec![
                gate(Gate::And, sig(i.w), lit("101"), 3),
                gate(Gate::Ne, n(0), lit("001"), 3),
                gate(Gate::Not, sig(i.c), sig(i.c), 1),
                gate(Gate::Nand, sig(i.a), sig(i.a), 1),
            ],
            vec![
                arm(Some(n(1)), 0..2, n(2), 2..3, 0),
                arm(None, 3..3, n(3), 3..4, 0),
            ],
            inertial,
        ),
        // y <= a after 2 ns when TRUE else b; (a condition known at elaboration)
        (
            vec![],
            vec![
                arm(Some(lit("1")), 0..0, sig(i.a), 0..0, 2),
                arm(None, 0..0, sig(i.b), 0..0, 0),
            ],
            inertial,
        ),
        // y <= b nor c when a = '0' or a = 'L'; (no arm taken otherwise)
        (
            vec![
                ProgNode {
                    op: ProgOp::Mask(i.a.into(), 0x44),
                    len: 1,
                },
                gate(Gate::Nor, sig(i.b), sig(i.c), 1),
            ],
            vec![arm(Some(n(0)), 0..1, n(1), 1..2, 0)],
            inertial,
        ),
        // y <= transport (a xnor b) or (a /= c) after 1 ns;
        (
            vec![
                gate(Gate::Xnor, sig(i.a), sig(i.b), 1),
                gate(Gate::Ne, sig(i.a), sig(i.c), 1),
                gate(Gate::Or, n(0), n(1), 1),
            ],
            vec![arm(None, 0..0, n(2), 0..3, 1)],
            DelayMode::Transport,
        ),
        // y <= c when w = "1X0" else a when b = '1' else 'Z';
        (
            vec![
                gate(Gate::Eq, sig(i.w), lit("1X0"), 3),
                ProgNode {
                    op: ProgOp::Mask(i.b.into(), 0x08),
                    len: 1,
                },
            ],
            vec![
                arm(Some(n(0)), 0..1, sig(i.c), 1..1, 0),
                arm(Some(n(1)), 1..2, sig(i.a), 2..2, 0),
                arm(None, 2..2, lit("Z"), 2..2, 0),
            ],
            inertial,
        ),
    ]
}

const W: [&str; 4] = ["001", "101", "1X0", "UUU"];

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Table,
    Nodes,
    /// The table, each run held against the nodes (`ProgProcess::checked`).
    Check,
}

/// Every input combination, one each 5 ns; the trace of `y` under program `k`.
fn run(k: usize, how: Mode) -> Vec<String> {
    let mut b = Builder::new();
    let one = "U".parse::<LogicVec>().unwrap();
    let ins = Ins {
        a: b.signal("a", SignalType::logic(1), &one),
        b: b.signal("b", SignalType::logic(1), &one),
        c: b.signal("c", SignalType::logic(1), &one),
        e: b.signal("e", BYTE, &[0]),
        w: b.signal(
            "w",
            SignalType::logic(3),
            &"UUU".parse::<LogicVec>().unwrap(),
        ),
    };
    let y = b.signal("y", SignalType::logic(1), &one);
    let dy = b.driver(y);
    let (nodes, arms, mode) = progs(ins).swap_remove(k);
    let parts = vec![ProgPart {
        elem: Elem::Logic,
        driver: dy,
        dst: Range::new(0, 1),
    }];
    let mut prog = ProgProcess::new(nodes, arms, parts, mode);
    assert!(prog.has_table(), "program {k} is not folded");
    prog = match how {
        Mode::Table => prog,
        Mode::Nodes => prog.without_table(),
        Mode::Check => prog.checked(),
    };
    b.process("prog", NONE, &[dy], prog);
    let ds = [ins.a, ins.b, ins.c, ins.e, ins.w].map(|s| b.driver(s));
    let mut x = 0usize;
    b.process(
        "stim",
        NONE,
        &ds,
        common::p(move |ctx| {
            let m = DelayMode::INERTIAL;
            for (j, d) in ds[..3].iter().enumerate() {
                ctx.assign_code(
                    *d,
                    None,
                    Time::ZERO,
                    (x / 9usize.pow(j as u32) % 9) as u8,
                    m,
                )?;
            }
            ctx.assign_bytes(ds[3], None, Time::ZERO, &[(x / 729 % 3) as u8], m)?;
            let w = W[x / 2187 % 4].parse::<LogicVec>().unwrap();
            ctx.assign(ds[4], None, &[(Time::ZERO, &w)], m)?;
            x += 1;
            if x < 4 * 2187 {
                ctx.wait_for(ns(5))?;
            }
            Ok(())
        }),
    );
    let (mut sim, trace) = build(b, Config::default());
    sim.run_until(ns(5 * 4 * 2187 + 100)).unwrap();
    let t: Vec<String> = trace
        .take()
        .into_iter()
        .filter(|l| l.contains(" y["))
        .collect();
    assert!(t.len() > 50, "program {k}: {t:?}");
    t
}

#[test]
fn a_folded_program_assigns_what_its_nodes_do() {
    for k in 0..progs(Ins {
        a: SignalId(0),
        b: SignalId(0),
        c: SignalId(0),
        e: SignalId(0),
        w: SignalId(0),
    })
    .len()
    {
        let t = run(k, Mode::Table);
        assert_eq!(t, run(k, Mode::Nodes), "program {k}");
        assert_eq!(t, run(k, Mode::Check), "program {k}");
    }
}

#[test]
fn a_program_with_too_many_input_codes_is_not_folded() {
    let mut b = Builder::new();
    let one = "U".parse::<LogicVec>().unwrap();
    let s: Vec<SignalId> = (0..5)
        .map(|i| b.signal(&format!("s{i}"), SignalType::logic(1), &one))
        .collect();
    let y = b.signal("y", SignalType::logic(1), &one);
    let d = b.driver(y);
    // Four relations of five elements read whole: 9^5 entries.
    let nodes = vec![
        gate(Gate::Eq, sig(s[0]), sig(s[1]), 1),
        gate(Gate::Eq, sig(s[2]), sig(s[3]), 1),
        gate(Gate::Eq, n_(0), sig(s[4]), 1),
        gate(Gate::Eq, n_(1), n_(2), 1),
    ];
    let parts = vec![ProgPart {
        elem: Elem::Logic,
        driver: d,
        dst: Range::new(0, 1),
    }];
    let p = ProgProcess::new(
        nodes,
        vec![arm(None, 0..0, n_(3), 0..4, 0)],
        parts,
        DelayMode::INERTIAL,
    );
    assert!(!p.has_table());
}

fn n_(j: u32) -> Opnd {
    Opnd::Node(j)
}
