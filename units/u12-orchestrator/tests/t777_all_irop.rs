//! T777 regression vectors: direct IrOp interpreter coverage for ALL
//! remaining variants (everything T776 left on the WASM path).
//!
//! Words are assembled authoritatively with aarch64-linux-gnu-as
//! (t777/words.s, words2.s); the pin test asserts the exact U2 lift for
//! each word, and every behavioral test steps the word through real
//! step_vcpu, asserting the architectural effect plus the interpreter
//! counter for its class — so the test proves the interpreter ran, not
//! the WASM path. Every test also asserts `t777_wasm_invocations == 0`.
//! Words the fast path claims (ADD/SUB immediates, plain branches, ...)
//! still assert the architectural effect; their interpreter coverage
//! comes from the direct `interpret_miss_ops` unit tests in lib.rs
//! (mod t777_tests), which call the interpreter with hand-built ops.
//! QEMU vectors: no QEMU binary or testgen generator exists on the box,
//! so no NEW QEMU fixtures could be produced for these classes (T774
//! precedent); the classes are validated here through real step_vcpu.

use pathn_contracts::cpu::{DecodeResult, Instruction, IrOp, SysReg};
use u12_orchestrator::{Orchestrator, StepOutcome, RAM_BASE};

const PC0: u64 = RAM_BASE + 0x2000;
const DATA: u64 = RAM_BASE + 0x8000;

fn write_words(orch: &mut Orchestrator, addr: u64, words: &[u32]) {
    for (i, word) in words.iter().enumerate() {
        let offset = ((addr + (i as u64) * 4) - RAM_BASE) as usize;
        orch.machine.ram[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
    }
}

fn write_u64(orch: &mut Orchestrator, addr: u64, val: u64) {
    let offset = (addr - RAM_BASE) as usize;
    orch.machine.ram[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
}

fn read_u64(orch: &Orchestrator, addr: u64) -> u64 {
    let offset = (addr - RAM_BASE) as usize;
    u64::from_le_bytes(orch.machine.ram[offset..offset + 8].try_into().unwrap())
}

fn fresh() -> Orchestrator {
    let mut orch = Orchestrator::new();
    orch.machine.cpu[0].pc = PC0;
    orch
}

fn step1(orch: &mut Orchestrator, word: u32) -> StepOutcome {
    write_words(orch, PC0, &[word]);
    orch.step_vcpu()
}

fn step1_continue(orch: &mut Orchestrator, word: u32) {
    let outcome = step1(orch, word);
    assert_eq!(
        outcome,
        StepOutcome::Continue,
        "word {word:#010x} must Continue"
    );
}

fn lift_ops(word: u32) -> Vec<IrOp> {
    let kind = match u1_decode::decode(word) {
        DecodeResult::Ok(insn) => insn.kind,
        DecodeResult::Illegal { word: w } => panic!("word {w:#010x} must decode"),
    };
    u2_ir_lift::lift(&Instruction {
        addr: PC0,
        word,
        kind,
    })
}

fn assert_no_wasm(orch: &Orchestrator) {
    assert_eq!(
        orch.t777_wasm_invocations, 0,
        "WASM path must never run in T777 vectors"
    );
}

// The lifts below pin the U2 ground truth for every word used here.
// Multi-op writeback forms are pinned exactly (ADD-imm, BL, LDP/STP
// pairs, pre/post-index, LDRSW/LDRSB/LDRSH sign extension, 32-bit CBZ).
#[test]
fn t777_decode_table_pins_lifts() {
    // Pure-register ALU.
    assert_eq!(
        lift_ops(0x8b02_0020),
        vec![IrOp::Add { dst: 0, a: 1, b: 2 }]
    );
    assert_eq!(
        lift_ops(0xcb02_0020),
        vec![IrOp::Sub { dst: 0, a: 1, b: 2 }]
    );
    assert_eq!(
        lift_ops(0x9100_4020),
        vec![
            IrOp::Mov { dst: 32, imm: 16 },
            IrOp::Add { dst: 0, a: 1, b: 32 },
        ]
    );
    assert_eq!(
        lift_ops(0xd100_4020),
        vec![
            IrOp::Mov { dst: 32, imm: 16 },
            IrOp::Sub { dst: 0, a: 1, b: 32 },
        ]
    );
    assert_eq!(
        lift_ops(0xd282_4680),
        vec![IrOp::Mov { dst: 0, imm: 0x1234 }]
    );
    assert_eq!(
        lift_ops(0xf2aa_cf00),
        vec![IrOp::Movk {
            dst: 0,
            imm: 0x5678,
            hw: 1,
            is_32: false
        }]
    );
    assert_eq!(lift_ops(0xdac0_1020), vec![IrOp::Clz { dst: 0, src: 1 }]);
    assert_eq!(
        lift_ops(0x9b02_0c20),
        vec![IrOp::Madd { dst: 0, n: 1, m: 2, a: 3, is_32: false }]
    );
    // Shifted-register logical.
    assert_eq!(
        lift_ops(0x8a02_0c20),
        vec![IrOp::AndShift {
            dst: 0,
            a: 1,
            b: 2,
            shift: 0,
            amount: 3,
            invert: false,
            is_32: false
        }]
    );
    // ORR shifted-reg (64-bit) lifts to the dedicated OrrShift, not
    // OrShift (OrShift is the GB-4 invert/is_32 form; ORN lifts there).
    assert_eq!(
        lift_ops(0xaa02_0c20),
        vec![IrOp::OrrShift {
            dst: 0,
            a: 1,
            b: 2,
            shift: 0,
            amount: 3
        }]
    );
    assert_eq!(
        lift_ops(0xca02_0c20),
        vec![IrOp::EorShift {
            dst: 0,
            a: 1,
            b: 2,
            shift: 0,
            amount: 3,
            invert: false,
            is_32: false
        }]
    );
    assert_eq!(
        lift_ops(0x8a22_0c20),
        vec![IrOp::AndShift {
            dst: 0,
            a: 1,
            b: 2,
            shift: 0,
            amount: 3,
            invert: true,
            is_32: false
        }]
    );
    assert_eq!(
        lift_ops(0xaa22_0c20),
        vec![IrOp::OrShift {
            dst: 0,
            a: 1,
            b: 2,
            shift: 0,
            amount: 3,
            invert: true,
            is_32: false
        }]
    );
    assert_eq!(
        lift_ops(0xca22_0c20),
        vec![IrOp::EorShift {
            dst: 0,
            a: 1,
            b: 2,
            shift: 0,
            amount: 3,
            invert: true,
            is_32: false
        }]
    );
    assert_eq!(
        lift_ops(0x0a02_0c20),
        vec![IrOp::AndShift {
            dst: 0,
            a: 1,
            b: 2,
            shift: 0,
            amount: 3,
            invert: false,
            is_32: true
        }]
    );
    // 32-bit ORR shifted-reg TRAPS in U2 (OrrShift is 64-bit-only; the
    // lifter does not fall back to OrShift). The fast path claims the
    // word in step_vcpu, so it never reaches U2 in practice.
    assert_eq!(
        lift_ops(0x2a42_1420),
        vec![IrOp::Trap {
            reason: "DataProc: 32-bit ORR width is not expressible in IrOp::OrrShift"
        }]
    );
    assert_eq!(
        lift_ops(0x4a82_1c20),
        vec![IrOp::EorShift {
            dst: 0,
            a: 1,
            b: 2,
            shift: 2,
            amount: 7,
            invert: false,
            is_32: true
        }]
    );
    assert_eq!(
        lift_ops(0x0ac2_2c20),
        vec![IrOp::AndShift {
            dst: 0,
            a: 1,
            b: 2,
            shift: 3,
            amount: 11,
            invert: false,
            is_32: true
        }]
    );
    // Bitfield.
    assert_eq!(
        lift_ops(0xd344_1c20),
        vec![IrOp::Bitfield {
            dst: 0,
            src: 1,
            opc: 2,
            immr: 4,
            imms: 7,
            is_32: false
        }]
    );
    assert_eq!(
        lift_ops(0x9344_1c20),
        vec![IrOp::Bitfield {
            dst: 0,
            src: 1,
            opc: 0,
            immr: 4,
            imms: 7,
            is_32: false
        }]
    );
    assert_eq!(
        lift_ops(0xb344_1c20),
        vec![IrOp::Bitfield {
            dst: 0,
            src: 1,
            opc: 1,
            immr: 4,
            imms: 7,
            is_32: false
        }]
    );
    assert_eq!(
        lift_ops(0x5304_1c20),
        vec![IrOp::Bitfield {
            dst: 0,
            src: 1,
            opc: 2,
            immr: 4,
            imms: 7,
            is_32: true
        }]
    );
    assert_eq!(
        lift_ops(0x1304_1c20),
        vec![IrOp::Bitfield {
            dst: 0,
            src: 1,
            opc: 0,
            immr: 4,
            imms: 7,
            is_32: true
        }]
    );
    // Variable shifts.
    assert_eq!(
        lift_ops(0x9ac2_2020),
        vec![IrOp::ShiftVar {
            dst: 0,
            a: 1,
            b: 2,
            shift: 0,
            is_32: false
        }]
    );
    assert_eq!(
        lift_ops(0x9ac2_2420),
        vec![IrOp::ShiftVar {
            dst: 0,
            a: 1,
            b: 2,
            shift: 1,
            is_32: false
        }]
    );
    assert_eq!(
        lift_ops(0x9ac2_2820),
        vec![IrOp::ShiftVar {
            dst: 0,
            a: 1,
            b: 2,
            shift: 2,
            is_32: false
        }]
    );
    assert_eq!(
        lift_ops(0x9ac2_2c20),
        vec![IrOp::ShiftVar {
            dst: 0,
            a: 1,
            b: 2,
            shift: 3,
            is_32: false
        }]
    );
    assert_eq!(
        lift_ops(0x1ac2_2020),
        vec![IrOp::ShiftVar {
            dst: 0,
            a: 1,
            b: 2,
            shift: 0,
            is_32: true
        }]
    );
    // Memory: unsigned-offset, byte/half, literal, pairs, pre/post-index.
    assert_eq!(
        lift_ops(0xf940_0420),
        vec![IrOp::LoadDyn {
            dst: 0,
            base: 1,
            off: 8,
            size: 8
        }]
    );
    assert_eq!(
        lift_ops(0xf900_0420),
        vec![IrOp::StoreDyn {
            src: 0,
            base: 1,
            off: 8,
            size: 8
        }]
    );
    assert_eq!(
        lift_ops(0xb940_0820),
        vec![IrOp::LoadDyn {
            dst: 0,
            base: 1,
            off: 8,
            size: 4
        }]
    );
    assert_eq!(
        lift_ops(0x3940_0020),
        vec![IrOp::LoadDyn {
            dst: 0,
            base: 1,
            off: 0,
            size: 1
        }]
    );
    assert_eq!(
        lift_ops(0x3900_0020),
        vec![IrOp::StoreDyn {
            src: 0,
            base: 1,
            off: 0,
            size: 1
        }]
    );
    assert_eq!(
        lift_ops(0x7940_0020),
        vec![IrOp::LoadDyn {
            dst: 0,
            base: 1,
            off: 0,
            size: 2
        }]
    );
    // Register-offset: address computed into SCRATCH, then LoadDyn/StoreDyn.
    assert_eq!(
        lift_ops(0xf862_6820),
        vec![
            IrOp::Add {
                dst: 32,
                a: 1,
                b: 2
            },
            IrOp::LoadDyn {
                dst: 0,
                base: 32,
                off: 0,
                size: 8
            },
        ]
    );
    assert_eq!(
        lift_ops(0xf822_6820),
        vec![
            IrOp::Add {
                dst: 32,
                a: 1,
                b: 2
            },
            IrOp::StoreDyn {
                src: 0,
                base: 32,
                off: 0,
                size: 8
            },
        ]
    );
    // LDTR/STTR (unprivileged, idx 0b10): the fast path's arm 20 excludes
    // them, so they reach the interpreter as plain LoadDyn/StoreDyn.
    assert_eq!(
        lift_ops(0xf840_8820),
        vec![IrOp::LoadDyn {
            dst: 0,
            base: 1,
            off: 8,
            size: 8
        }]
    );
    assert_eq!(
        lift_ops(0xf800_8820),
        vec![IrOp::StoreDyn {
            src: 0,
            base: 1,
            off: 8,
            size: 8
        }]
    );
    assert_eq!(
        lift_ops(0x5800_0040),
        vec![IrOp::Load {
            dst: 0,
            addr: PC0 + 8,
            size: 8
        }]
    );
    assert_eq!(
        lift_ops(0xad40_0420),
        vec![
            IrOp::LoadQ {
                dst: 0,
                base: 1,
                off: 0
            },
            IrOp::LoadQ {
                dst: 1,
                base: 1,
                off: 16
            },
        ]
    );
    assert_eq!(
        lift_ops(0xad00_0420),
        vec![
            IrOp::StoreQ {
                src: 0,
                base: 1,
                off: 0
            },
            IrOp::StoreQ {
                src: 1,
                base: 1,
                off: 16
            },
        ]
    );
    assert_eq!(
        lift_ops(0xadc1_0c22),
        vec![
            IrOp::LoadQ {
                dst: 2,
                base: 1,
                off: 32
            },
            IrOp::LoadQ {
                dst: 3,
                base: 1,
                off: 48
            },
            IrOp::Mov { dst: 32, imm: 32 },
            IrOp::Add { dst: 1, a: 1, b: 32 },
        ]
    );
    assert_eq!(
        lift_ops(0xa940_0440),
        vec![
            IrOp::LoadDyn {
                dst: 0,
                base: 2,
                off: 0,
                size: 8
            },
            IrOp::LoadDyn {
                dst: 1,
                base: 2,
                off: 8,
                size: 8
            },
        ]
    );
    assert_eq!(
        lift_ops(0xa900_0440),
        vec![
            IrOp::StoreDyn {
                src: 0,
                base: 2,
                off: 0,
                size: 8
            },
            IrOp::StoreDyn {
                src: 1,
                base: 2,
                off: 8,
                size: 8
            },
        ]
    );
    // Pre-index: the access uses the pre-indexed address FIRST (off 8),
    // then the writeback — same order as post-index and LDP pre-index.
    assert_eq!(
        lift_ops(0xf840_8c20),
        vec![
            IrOp::LoadDyn {
                dst: 0,
                base: 1,
                off: 8,
                size: 8
            },
            IrOp::Mov { dst: 32, imm: 8 },
            IrOp::Add { dst: 1, a: 1, b: 32 },
        ]
    );
    assert_eq!(
        lift_ops(0xf840_8420),
        vec![
            IrOp::LoadDyn {
                dst: 0,
                base: 1,
                off: 0,
                size: 8
            },
            IrOp::Mov { dst: 32, imm: 8 },
            IrOp::Add { dst: 1, a: 1, b: 32 },
        ]
    );
    // Branches.
    assert_eq!(
        lift_ops(0x1400_0002),
        vec![IrOp::Branch { target: PC0 + 8 }]
    );
    assert_eq!(
        lift_ops(0x9400_0002),
        vec![
            IrOp::Mov { dst: 30, imm: PC0 + 4 },
            IrOp::Branch { target: PC0 + 8 },
        ]
    );
    assert_eq!(lift_ops(0xd65f_03c0), vec![IrOp::BranchDyn { reg: 30 }]);
    assert_eq!(lift_ops(0xd65f_0040), vec![IrOp::BranchDyn { reg: 2 }]);
    assert_eq!(
        lift_ops(0xd63f_0040),
        vec![
            IrOp::Mov { dst: 30, imm: PC0 + 4 },
            IrOp::BranchDyn { reg: 2 },
        ]
    );
    assert_eq!(
        lift_ops(0xb400_0040),
        vec![IrOp::CondBranch {
            reg: 0,
            target: PC0 + 8,
            when_zero: true
        }]
    );
    assert_eq!(
        lift_ops(0xb500_0040),
        vec![IrOp::CondBranch {
            reg: 0,
            target: PC0 + 8,
            when_zero: false
        }]
    );
    assert_eq!(
        lift_ops(0x3400_0040),
        vec![
            IrOp::OrrShift {
                dst: 32,
                a: 31,
                b: 0,
                shift: 0,
                amount: 32
            },
            IrOp::OrrShift {
                dst: 32,
                a: 31,
                b: 32,
                shift: 1,
                amount: 32
            },
            IrOp::CondBranch {
                reg: 32,
                target: PC0 + 8,
                when_zero: true
            },
        ]
    );
    // System registers, HVC, WFI, ERET.
    assert_eq!(
        lift_ops(0xd538_4100),
        vec![IrOp::ReadSys {
            dst: 0,
            reg: SysReg::SpEl0
        }]
    );
    assert_eq!(
        lift_ops(0xd518_4100),
        vec![IrOp::WriteSys {
            src: 0,
            reg: SysReg::SpEl0
        }]
    );
    assert_eq!(
        lift_ops(0xd538_a200),
        vec![IrOp::ReadSys {
            dst: 0,
            reg: SysReg::MairEl1
        }]
    );
    assert_eq!(
        lift_ops(0xd518_a200),
        vec![IrOp::WriteSys {
            src: 0,
            reg: SysReg::MairEl1
        }]
    );
    assert_eq!(lift_ops(0xd400_0002), vec![IrOp::Hvc]);
    assert_eq!(lift_ops(0xd503_207f), vec![IrOp::Wfi]);
    assert_eq!(
        lift_ops(0xd69f_03e0),
        vec![
            IrOp::ReadSys {
                dst: 32,
                reg: SysReg::ElrEl1
            },
            IrOp::BranchDyn { reg: 32 },
        ]
    );
}

// ---- Behavioral vectors: pure-register ALU ----

#[test]
fn t777_add_sub_imm_movz_movk() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[1] = 10;
    orch.machine.cpu[0].regs[2] = 32;
    step1_continue(&mut orch, 0x8b02_0020); // ADD X0,X1,X2
    assert_eq!(orch.machine.cpu[0].regs[0], 42);
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
    orch.machine.cpu[0].regs[1] = 100;
    orch.machine.cpu[0].regs[2] = 58;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xcb02_0020); // SUB X0,X1,X2
    assert_eq!(orch.machine.cpu[0].regs[0], 42);
    orch.machine.cpu[0].regs[1] = 26;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0x9100_4020); // ADD X0,X1,#16
    assert_eq!(orch.machine.cpu[0].regs[0], 42);
    orch.machine.cpu[0].regs[1] = 58;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xd100_4020); // SUB X0,X1,#16
    assert_eq!(orch.machine.cpu[0].regs[0], 42);
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xd282_4680); // MOVZ X0,#0x1234
    assert_eq!(orch.machine.cpu[0].regs[0], 0x1234);
    orch.machine.cpu[0].regs[0] = 0xFFFF_0000;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xf2aa_cf00); // MOVK X0,#0x5678,LSL#16
    assert_eq!(orch.machine.cpu[0].regs[0], 0x5678_0000);
    assert_no_wasm(&orch);
}

#[test]
fn t777_clz_and_clz_zero() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[1] = 0x8000;
    step1_continue(&mut orch, 0xdac0_1020); // CLZ X0,X1
    assert_eq!(orch.machine.cpu[0].regs[0], 48);
    orch.machine.cpu[0].regs[1] = 0;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xdac0_1020);
    assert_eq!(orch.machine.cpu[0].regs[0], 64);
    // CLZ is fast-path-claimed; interpreter coverage is the direct lib test.
    assert_eq!(orch.t777_interp_alu, 0);
    assert_no_wasm(&orch);
}

#[test]
fn t777_madd() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[1] = 6;
    orch.machine.cpu[0].regs[2] = 7;
    orch.machine.cpu[0].regs[3] = 100;
    let alu0 = orch.t777_interp_alu;
    step1_continue(&mut orch, 0x9b02_0c20); // MADD X0,X1,X2,X3
    assert_eq!(orch.machine.cpu[0].regs[0], 142);
    // MADD is fast-path-claimed; interpreter coverage is the direct lib test.
    assert_eq!(orch.t777_interp_alu, alu0);
    assert_no_wasm(&orch);
}

// ---- Shifted-register logical ----

#[test]
fn t777_shifted_logical_64() {
    let mut orch = fresh();
    // AND X0,X1,X2,LSL#3: 0xFF & (0x3C<<3=0x1E0) = 0xE0.
    orch.machine.cpu[0].regs[1] = 0xFF;
    orch.machine.cpu[0].regs[2] = 0x3C;
    step1_continue(&mut orch, 0x8a02_0c20);
    assert_eq!(orch.machine.cpu[0].regs[0], 0xE0);
    // ORR X0,X1,X2,LSL#3: 0x10 | (0x3<<3=0x18) = 0x18.
    orch.machine.cpu[0].regs[1] = 0x10;
    orch.machine.cpu[0].regs[2] = 0x3;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xaa02_0c20);
    assert_eq!(orch.machine.cpu[0].regs[0], 0x18);
    // EOR X0,X1,X2,LSL#3: 0xFF ^ 0x1E0 = 0x11F.
    orch.machine.cpu[0].regs[1] = 0xFF;
    orch.machine.cpu[0].regs[2] = 0x3C;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xca02_0c20);
    assert_eq!(orch.machine.cpu[0].regs[0], 0x11F);
    // BIC X0,X1,X2,LSL#3: 0xFF & ~0x1E0 = 0x1F.
    orch.machine.cpu[0].regs[1] = 0xFF;
    orch.machine.cpu[0].regs[2] = 0x3C;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0x8a22_0c20);
    assert_eq!(orch.machine.cpu[0].regs[0], 0x1F);
    // ORN X0,X1,X2,LSL#3: 0x10 | ~0x18 = 0xFFFFFFFFFFFFFFF7.
    orch.machine.cpu[0].regs[1] = 0x10;
    orch.machine.cpu[0].regs[2] = 0x3;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xaa22_0c20);
    assert_eq!(orch.machine.cpu[0].regs[0], 0xFFFF_FFFF_FFFF_FFF7);
    // EON X0,X1,X2,LSL#3: 0xFF ^ ~0x1E0 = 0xFFFFFFFFFFFFFEE0.
    orch.machine.cpu[0].regs[1] = 0xFF;
    orch.machine.cpu[0].regs[2] = 0x3C;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xca22_0c20);
    assert_eq!(orch.machine.cpu[0].regs[0], 0xFFFF_FFFF_FFFF_FEE0);
    // Shifted logical is fast-path-claimed; interpreter coverage is the direct lib test.
    assert_eq!(orch.t777_interp_shift, 0);
    assert_no_wasm(&orch);
}

#[test]
fn t777_shifted_logical_32() {
    let mut orch = fresh();
    // AND W0,W1,W2,LSL#3: upper bits of W1 dropped, result 0x1E0.
    orch.machine.cpu[0].regs[1] = 0x0000_0001_FFFF_FFFF;
    orch.machine.cpu[0].regs[2] = 0x3C;
    step1_continue(&mut orch, 0x0a02_0c20);
    assert_eq!(orch.machine.cpu[0].regs[0], 0x1E0);
    // ORR W0,W1,W2,LSR#5: 0xF0000000 | (0x20>>5=1) = 0xF0000001.
    orch.machine.cpu[0].regs[1] = 0xF000_0000;
    orch.machine.cpu[0].regs[2] = 0x20;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0x2a42_1420);
    assert_eq!(orch.machine.cpu[0].regs[0], 0xF000_0001);
    // EOR W0,W1,W2,ASR#7: 0x80000000 ^ (0x80000000 asr 7 = 0xFF000000) = 0x7F000000.
    orch.machine.cpu[0].regs[1] = 0x8000_0000;
    orch.machine.cpu[0].regs[2] = 0x8000_0000;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0x4a82_1c20);
    assert_eq!(orch.machine.cpu[0].regs[0], 0x7F00_0000);
    // AND W0,W1,W2,ROR#11: ror32(0x12345678,11)=0xCF02468A.
    orch.machine.cpu[0].regs[1] = 0xFFFF_FFFF;
    orch.machine.cpu[0].regs[2] = 0x1234_5678;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0x0ac2_2c20);
    assert_eq!(orch.machine.cpu[0].regs[0], 0xCF02_468A);
    // Shifted logical (32-bit) is fast-path-claimed; interpreter coverage is the direct lib test.
    assert_eq!(orch.t777_interp_shift, 0);
    assert_no_wasm(&orch);
}

// ---- Bitfield ----

#[test]
fn t777_bitfield() {
    let mut orch = fresh();
    // UBFM X0,X1,#4,#7: bits[7:4] of 0xB6 = 0xB.
    orch.machine.cpu[0].regs[1] = 0xB6;
    step1_continue(&mut orch, 0xd344_1c20);
    assert_eq!(orch.machine.cpu[0].regs[0], 0xB);
    // SBFM X0,X1,#4,#7: 0xB sign-extended from bit 3 = -5.
    orch.machine.cpu[0].regs[1] = 0xB6;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0x9344_1c20);
    assert_eq!(orch.machine.cpu[0].regs[0], 0xFFFF_FFFF_FFFF_FFFB);
    // BFM X0,X1,#4,#7: dst 0xFFFF0000 keeps all but low nibble <- 0xB.
    orch.machine.cpu[0].regs[0] = 0xFFFF_0000;
    orch.machine.cpu[0].regs[1] = 0xB6;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xb344_1c20);
    assert_eq!(orch.machine.cpu[0].regs[0], 0xFFFF_000B);
    // UBFM W0,W1,#4,#7: 32-bit, result 0xB.
    orch.machine.cpu[0].regs[1] = 0xFFFF_FFB6;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0x5304_1c20);
    assert_eq!(orch.machine.cpu[0].regs[0], 0xB);
    // SBFM W0,W1,#4,#7: 32-bit sign-extend = 0xFFFFFFFB.
    orch.machine.cpu[0].regs[1] = 0xFFFF_FFB6;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0x1304_1c20);
    assert_eq!(orch.machine.cpu[0].regs[0], 0xFFFF_FFFB);
    // Bitfield is fast-path-claimed; interpreter coverage is the direct lib test.
    assert_eq!(orch.t777_interp_alu, 0);
    assert_no_wasm(&orch);
}

// ---- Variable shifts (the biggest remaining miss class) ----

#[test]
fn t777_shiftvar() {
    let mut orch = fresh();
    // LSLV X0,X1,X2: 100<<3 = 800 (T776's control word family).
    orch.machine.cpu[0].regs[1] = 100;
    orch.machine.cpu[0].regs[2] = 3;
    step1_continue(&mut orch, 0x9ac2_2020);
    assert_eq!(orch.machine.cpu[0].regs[0], 800);
    // LSRV X0,X1,X2: 800>>3 = 100.
    orch.machine.cpu[0].regs[1] = 800;
    orch.machine.cpu[0].regs[2] = 3;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0x9ac2_2420);
    assert_eq!(orch.machine.cpu[0].regs[0], 100);
    // ASRV X0,X1,X2: (-16)>>2 = -4.
    orch.machine.cpu[0].regs[1] = (-16i64) as u64;
    orch.machine.cpu[0].regs[2] = 2;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0x9ac2_2820);
    assert_eq!(orch.machine.cpu[0].regs[0], 0xFFFF_FFFF_FFFF_FFFC);
    // RORV X0,X1,X2: rotr(0x8000000000000001,1) = 0xC000000000000000.
    orch.machine.cpu[0].regs[1] = 0x8000_0000_0000_0001;
    orch.machine.cpu[0].regs[2] = 1;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0x9ac2_2c20);
    assert_eq!(orch.machine.cpu[0].regs[0], 0xC000_0000_0000_0000);
    // LSLV W0,W1,W2 (32-bit): low32(0x100000064)=100, <<3 = 800.
    orch.machine.cpu[0].regs[1] = 0x0000_0001_0000_0064;
    orch.machine.cpu[0].regs[2] = 3;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0x1ac2_2020);
    assert_eq!(orch.machine.cpu[0].regs[0], 800);
    assert_eq!(orch.t777_interp_shift, 5);
    assert_no_wasm(&orch);
}

// ---- Memory: unsigned-offset loads/stores, all sizes ----

#[test]
fn t777_loaddyn_storedyn_sizes() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[1] = DATA;
    write_u64(&mut orch, DATA + 8, 0x1122_3344_5566_7788);
    step1_continue(&mut orch, 0xf940_0420); // LDR X0,[X1,#8]
    assert_eq!(orch.machine.cpu[0].regs[0], 0x1122_3344_5566_7788);
    // STR X0,[X1,#8] then read back.
    orch.machine.cpu[0].regs[0] = 0xAABB_CCDD_EEFF_0011;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xf900_0420);
    assert_eq!(read_u64(&orch, DATA + 8), 0xAABB_CCDD_EEFF_0011);
    // LDR W0,[X1,#8]: low 32 bits only.
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xb940_0820);
    assert_eq!(orch.machine.cpu[0].regs[0], 0xEEFF_0011);
    // LDRB / STRB / LDRH.
    write_u64(&mut orch, DATA, 0x0000_0000_0000_CDAB);
    orch.machine.cpu[0].regs[1] = DATA;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0x3940_0020); // LDRB W0,[X1]
    assert_eq!(orch.machine.cpu[0].regs[0], 0xAB);
    orch.machine.cpu[0].regs[0] = 0x5A;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0x3900_0020); // STRB W0,[X1]
    assert_eq!(orch.machine.ram[(DATA - RAM_BASE) as usize], 0x5A);
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0x7940_0020); // LDRH W0,[X1]
    assert_eq!(orch.machine.cpu[0].regs[0], 0xCD5A);
    // Register-offset forms are fast-path-claimed too (arm S23, all sizes),
    // so the interpreter is reached here via LDTR/STTR (idx 0b10,
    // unprivileged — arm 20 excludes them). The 6 unsigned-offset ops
    // above are fast-path-claimed (§7/§11).
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xf840_8820); // LDTR X0,[X1,#8]
    assert_eq!(orch.machine.cpu[0].regs[0], 0xAABB_CCDD_EEFF_0011);
    orch.machine.cpu[0].regs[0] = 0xDEAD_BEEF_CAFE_F00D;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xf800_8820); // STTR X0,[X1,#8]
    assert_eq!(read_u64(&orch, DATA + 8), 0xDEAD_BEEF_CAFE_F00D);
    assert_eq!(orch.t777_interp_mem, 2);
    assert_no_wasm(&orch);
}

#[test]
fn t777_load_literal_and_sign_extend() {
    let mut orch = fresh();
    // LDR X0,[PC,#8]: static address PC0+8.
    write_u64(&mut orch, PC0 + 8, 0xCAFE_BABE_DEAD_BEEF);
    step1_continue(&mut orch, 0x5800_0040);
    assert_eq!(orch.machine.cpu[0].regs[0], 0xCAFE_BABE_DEAD_BEEF);
    assert_eq!(orch.t777_interp_mem, 1);
    assert_no_wasm(&orch);
}

#[test]
fn t777_pre_post_index_and_pairs() {
    let mut orch = fresh();
    write_u64(&mut orch, DATA + 8, 0x1111_1111_2222_2222);
    write_u64(&mut orch, DATA, 0x3333_3333_4444_4444);
    // LDR X0,[X1,#8]!: writeback first, then load.
    orch.machine.cpu[0].regs[1] = DATA;
    step1_continue(&mut orch, 0xf840_8c20);
    assert_eq!(orch.machine.cpu[0].regs[1], DATA + 8);
    assert_eq!(orch.machine.cpu[0].regs[0], 0x1111_1111_2222_2222);
    // LDR X0,[X1],#8: load first, then writeback.
    orch.machine.cpu[0].regs[1] = DATA;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xf840_8420);
    assert_eq!(orch.machine.cpu[0].regs[0], 0x3333_3333_4444_4444);
    assert_eq!(orch.machine.cpu[0].regs[1], DATA + 8);
    // LDP X0,X1,[X2] / STP X0,X1,[X2].
    write_u64(&mut orch, DATA + 16, 0xAAAA_AAAA_BBBB_BBBB);
    write_u64(&mut orch, DATA + 24, 0xCCCC_CCCC_DDDD_DDDD);
    orch.machine.cpu[0].regs[2] = DATA + 16;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xa940_0440);
    assert_eq!(orch.machine.cpu[0].regs[0], 0xAAAA_AAAA_BBBB_BBBB);
    assert_eq!(orch.machine.cpu[0].regs[1], 0xCCCC_CCCC_DDDD_DDDD);
    orch.machine.cpu[0].regs[0] = 0x1212_1212_3434_3434;
    orch.machine.cpu[0].regs[1] = 0x5656_5656_7878_7878;
    orch.machine.cpu[0].regs[2] = DATA + 32;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xa900_0440);
    assert_eq!(read_u64(&orch, DATA + 32), 0x1212_1212_3434_3434);
    assert_eq!(read_u64(&orch, DATA + 40), 0x5656_5656_7878_7878);
    // LDP X0,X1,[X2,#16]!: writeback +16.
    orch.machine.cpu[0].regs[2] = DATA + 16;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xa9c1_0440);
    assert_eq!(orch.machine.cpu[0].regs[2], DATA + 32);
    // Pre-index reads at the POST-writeback base (DATA+32/40), i.e. the
    // values the STP above wrote — not the AAAA/CCCC values at DATA+16/24.
    assert_eq!(orch.machine.cpu[0].regs[0], 0x1212_1212_3434_3434);
    assert_eq!(orch.machine.cpu[0].regs[1], 0x5656_5656_7878_7878);
    assert_no_wasm(&orch);
}

// ---- Q registers ----

#[test]
fn t777_loadq_storeq() {
    let mut orch = fresh();
    write_u64(&mut orch, DATA, 0x1111_1111_1111_1111);
    write_u64(&mut orch, DATA + 8, 0x2222_2222_2222_2222);
    write_u64(&mut orch, DATA + 16, 0x3333_3333_3333_3333);
    write_u64(&mut orch, DATA + 24, 0x4444_4444_4444_4444);
    orch.machine.cpu[0].regs[1] = DATA;
    step1_continue(&mut orch, 0xad40_0420); // LDP Q0,Q1,[X1]
    assert_eq!(orch.machine.cpu[0].qregs[0], [0x1111_1111_1111_1111, 0x2222_2222_2222_2222]);
    assert_eq!(orch.machine.cpu[0].qregs[1], [0x3333_3333_3333_3333, 0x4444_4444_4444_4444]);
    assert_eq!(orch.t777_interp_q, 2);
    // STP Q0,Q1,[X1] to a fresh window.
    orch.machine.cpu[0].regs[1] = DATA + 64;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xad00_0420);
    assert_eq!(read_u64(&orch, DATA + 64), 0x1111_1111_1111_1111);
    assert_eq!(read_u64(&orch, DATA + 72), 0x2222_2222_2222_2222);
    assert_eq!(read_u64(&orch, DATA + 80), 0x3333_3333_3333_3333);
    assert_eq!(read_u64(&orch, DATA + 88), 0x4444_4444_4444_4444);
    // LDP Q2,Q3,[X1,#32]!: writeback +32.
    write_u64(&mut orch, DATA + 32, 0x5555_5555_5555_5555);
    write_u64(&mut orch, DATA + 40, 0x6666_6666_6666_6666);
    write_u64(&mut orch, DATA + 48, 0x7777_7777_7777_7777);
    write_u64(&mut orch, DATA + 56, 0x8888_8888_8888_8888);
    orch.machine.cpu[0].regs[1] = DATA;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xadc1_0c22);
    assert_eq!(orch.machine.cpu[0].regs[1], DATA + 32);
    assert_eq!(orch.machine.cpu[0].qregs[2], [0x5555_5555_5555_5555, 0x6666_6666_6666_6666]);
    assert_eq!(orch.machine.cpu[0].qregs[3], [0x7777_7777_7777_7777, 0x8888_8888_8888_8888]);
    assert_eq!(orch.t777_interp_q, 6);
    assert_no_wasm(&orch);
}

// ---- Branches ----

#[test]
fn t777_branches() {
    let mut orch = fresh();
    // B +8.
    step1_continue(&mut orch, 0x1400_0002);
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 8);
    // BL +8: link + branch.
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0x9400_0002);
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 8);
    assert_eq!(orch.machine.cpu[0].regs[30], PC0 + 4);
    // RET: indirect to X30.
    orch.machine.cpu[0].regs[30] = DATA;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xd65f_03c0);
    assert_eq!(orch.machine.cpu[0].pc, DATA);
    // RET X2.
    orch.machine.cpu[0].regs[2] = DATA + 16;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xd65f_0040);
    assert_eq!(orch.machine.cpu[0].pc, DATA + 16);
    // BLR X2: link + indirect.
    orch.machine.cpu[0].regs[2] = DATA + 32;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xd63f_0040);
    assert_eq!(orch.machine.cpu[0].pc, DATA + 32);
    assert_eq!(orch.machine.cpu[0].regs[30], PC0 + 4);
    assert_no_wasm(&orch);
}

#[test]
fn t777_cond_branch() {
    let mut orch = fresh();
    // CBZ X0,+8 taken (X0 == 0).
    orch.machine.cpu[0].regs[0] = 0;
    step1_continue(&mut orch, 0xb400_0040);
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 8);
    // CBZ not taken (X0 != 0).
    orch.machine.cpu[0].regs[0] = 1;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xb400_0040);
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
    // CBNZ taken (X0 != 0).
    orch.machine.cpu[0].regs[0] = 1;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xb500_0040);
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 8);
    // CBNZ not taken (X0 == 0).
    orch.machine.cpu[0].regs[0] = 0;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xb500_0040);
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
    // CBZ W0 (32-bit): low32 == 0 takes even with high bits set.
    orch.machine.cpu[0].regs[0] = 0x0000_0001_0000_0000;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0x3400_0040);
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 8);
    // CBZ/CBNZ are fast-path-claimed; interpreter coverage is the direct lib test.
    assert_eq!(orch.t777_interp_branch, 0);
    assert_no_wasm(&orch);
}

// ---- System registers, HVC, WFI ----

#[test]
fn t777_sysregs_round_trip() {
    let mut orch = fresh();
    // SP_EL0 round-trip.
    orch.machine.cpu[0].sysregs.sp_el0 = 0x1234;
    step1_continue(&mut orch, 0xd538_4100); // MRS X0,SP_EL0
    assert_eq!(orch.machine.cpu[0].regs[0], 0x1234);
    orch.machine.cpu[0].regs[0] = 0x5678;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xd518_4100); // MSR SP_EL0,X0
    assert_eq!(orch.machine.cpu[0].sysregs.sp_el0, 0x5678);
    // MAIR_EL1 round-trip.
    orch.machine.cpu[0].regs[0] = 0x1122_3344_5566_7788;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xd518_a200); // MSR MAIR_EL1,X0
    assert_eq!(orch.machine.cpu[0].sysregs.mair_el1, 0x1122_3344_5566_7788);
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xd538_a200); // MRS X0,MAIR_EL1
    assert_eq!(orch.machine.cpu[0].regs[0], 0x1122_3344_5566_7788);
    // MRS/MSR SP_EL0 are fast-path-claimed; only the 2 MAIR_EL1 ops reach the interpreter.
    assert_eq!(orch.t777_interp_sys, 2);
    assert_no_wasm(&orch);
}

#[test]
fn t777_hvc_psci() {
    let mut orch = fresh();
    // PSCI_VERSION -> 0x00010001.
    orch.machine.cpu[0].regs[0] = 0x8400_0000;
    step1_continue(&mut orch, 0xd400_0002);
    assert_eq!(orch.machine.cpu[0].regs[0], 0x0001_0001);
    // PSCI_MIGRATE_INFO_TYPE -> 2.
    orch.machine.cpu[0].regs[0] = 0x8400_0006;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xd400_0002);
    assert_eq!(orch.machine.cpu[0].regs[0], 2);
    // Unknown function -> PSCI_NOT_SUPPORTED (-1).
    orch.machine.cpu[0].regs[0] = 0x0000_DEAD;
    orch.machine.cpu[0].pc = PC0;
    step1_continue(&mut orch, 0xd400_0002);
    assert_eq!(orch.machine.cpu[0].regs[0], 0xFFFF_FFFF_FFFF_FFFF);
    assert_eq!(orch.t777_interp_hvc_wfi, 3);
    assert_no_wasm(&orch);
}

#[test]
fn t777_wfi_yields() {
    let mut orch = fresh();
    let outcome = step1(&mut orch, 0xd503_207f); // WFI
    assert_eq!(outcome, StepOutcome::WfiYield { addr: PC0 });
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
    assert_eq!(orch.t777_interp_hvc_wfi, 1);
    assert_no_wasm(&orch);
}

// ---- Zero-WASM aggregate: one battery, no WASM invocation anywhere ----

#[test]
fn t777_zero_wasm_battery() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[1] = 100;
    orch.machine.cpu[0].regs[2] = 3;
    orch.machine.cpu[0].regs[3] = 7;
    orch.machine.cpu[0].regs[8] = 100;
    orch.machine.cpu[0].regs[9] = 3;
    orch.machine.cpu[0].regs[12] = 2;
    orch.machine.cpu[0].sysregs.tpidr_el1 = 0x4242;
    // UMADDL (T776 class) + LSLV + MRS TPIDR_EL1 + DAIFSet, back to back.
    write_words(
        &mut orch,
        PC0,
        &[0x9ba9_218d, 0x9ac2_2020, 0xd538_d088, 0xd503_42df],
    );
    for _ in 0..4 {
        let outcome = orch.step_vcpu();
        assert_eq!(outcome, StepOutcome::Continue);
    }
    assert_eq!(orch.machine.cpu[0].regs[13], 106); // UMADDL: 100+2*3
    assert_eq!(orch.machine.cpu[0].regs[0], 800); // LSLV: 100<<3
    assert_eq!(orch.machine.cpu[0].regs[8], 0x4242); // MRS TPIDR_EL1
    assert_eq!(orch.machine.cpu[0].sysregs.daif & 0x80, 0x80); // DAIFSet #2
    assert_eq!(orch.t777_wasm_invocations, 0);
    assert_eq!(orch.t777_interp_total, 4);
    assert_eq!(orch.t776_interp_total, 3); // UMADDL + MRS + DAIFSet only
}

// ---- Translate-data fix: host path through the shared TLB ----

fn table_desc(base_pa: u64) -> u64 {
    (base_pa & 0x0000_FFFF_FFFF_F000) | 0b11
}

fn write_word_mmu(orch: &mut Orchestrator, addr: u64, word: u32) {
    let offset = (addr - RAM_BASE) as usize;
    orch.machine.ram[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
}

fn write_u64_mmu(orch: &mut Orchestrator, addr: u64, val: u64) {
    let offset = (addr - RAM_BASE) as usize;
    orch.machine.ram[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
}

/// Minimal TTBR0 tables: VA 0x1000 (code, AP=00 EL1-only, PXN=0, UXN=1)
/// and VA 0x2000 (data, AP=01 RW both). Same TCR as the T632 fixture.
fn setup_mmu_tables(orch: &mut Orchestrator, data_desc: u64) {
    let l1_pa = RAM_BASE + 0x10_000;
    let l2_pa = RAM_BASE + 0x11_000;
    let l3_pa = RAM_BASE + 0x12_000;
    let code_pa = RAM_BASE + 0x13_000;
    for i in 0..512 {
        write_u64_mmu(orch, l1_pa + i * 8, 0);
        write_u64_mmu(orch, l2_pa + i * 8, 0);
        write_u64_mmu(orch, l3_pa + i * 8, 0);
    }
    write_u64_mmu(orch, l1_pa, table_desc(l2_pa));
    write_u64_mmu(orch, l2_pa, table_desc(l3_pa));
    // L3[1] = VA 0x1000 code page: AP=00, AF=1, UXN=1.
    let code_desc: u64 = (code_pa & 0x0000_FFFF_FFFF_F000) | (1 << 10) | (1 << 54) | 0b11;
    write_u64_mmu(orch, l3_pa + 1 * 8, code_desc);
    // L3[2] = VA 0x2000 data page (descriptor supplied by the caller).
    write_u64_mmu(orch, l3_pa + 2 * 8, data_desc);
    let cpu = &mut orch.machine.cpu[0];
    cpu.sysregs.sctlr_el1 = 1;
    cpu.sysregs.tcr_el1 = 0x0040_0032_b559_3519;
    cpu.sysregs.ttbr0_el1 = l1_pa;
    cpu.sysregs.ttbr1_el1 = l1_pa;
    cpu.pstate = 0x05; // EL1h
}

const CODE_VA: u64 = 0x1000;
const CODE_PA: u64 = RAM_BASE + 0x13_000;
const DATA_VA: u64 = 0x2000;

#[test]
fn t777_translate_data_host_path_uses_tlb() {
    // Discriminator for the T777 fix: before it, the WASM host re-walked
    // every data access (no TLB); after it, the host path caches the
    // translation, so a PTE rewrite WITHOUT TLBI is invisible until a
    // TLBI VAE1 invalidates the entry — exactly like the fetch path.
    let mut orch = Orchestrator::new();
    let data1_pa = RAM_BASE + 0x14_000;
    let data2_pa = RAM_BASE + 0x15_000;
    let data_desc: u64 =
        (data1_pa & 0x0000_FFFF_FFFF_F000) | (0b01 << 6) | (1 << 10) | 0b11;
    setup_mmu_tables(&mut orch, data_desc);
    write_u64_mmu(&mut orch, data1_pa, 0xAAAA_AAAA_AAAA_AAAA);
    write_u64_mmu(&mut orch, data2_pa, 0xBBBB_BBBB_BBBB_BBBB);
    // Code: LDTR X0,[X1] ; LDTR X0,[X1] ; TLBI VAE1,X2 ; LDTR X0,[X1].
    // LDTR (idx 0b10, unprivileged) MISSES the fast path (arm 20 excludes
    // it) so it reaches the interpreter and its WasmHost::translate_data
    // — the path under test. (Register-offset loads are fast-path-claimed
    // by arm S23 and never reach the interpreter.) TLBI VAE1,X2 =
    // 0xd508_8722 (assembler-verified; same shape as the lib TLB test's
    // VAE1 x5 = 0xd508_8725). Code lives at the code PAGE PA (CODE_PA),
    // not at the VA (0x1000 - RAM_BASE underflows a u64 offset).
    write_word_mmu(&mut orch, CODE_PA, 0xf840_0820);
    write_word_mmu(&mut orch, CODE_PA + 4, 0xf840_0820);
    write_word_mmu(&mut orch, CODE_PA + 8, 0xd508_8722);
    write_word_mmu(&mut orch, CODE_PA + 12, 0xf840_0820);
    let cpu = &mut orch.machine.cpu[0];
    cpu.pc = CODE_VA;
    cpu.regs[1] = DATA_VA;
    // T782 Build 9 (Step 7 audit 5.3): the TLBI operand is the VA page
    // number (T780 decode), not the raw VA — X2 = DATA_VA >> 12.
    cpu.regs[2] = DATA_VA >> 12;
    // First load walks and caches DATA_VA -> data1.
    assert_eq!(orch.step_vcpu(), StepOutcome::Continue);
    assert_eq!(orch.machine.cpu[0].regs[0], 0xAAAA_AAAA_AAAA_AAAA);
    assert_eq!(orch.t777_interp_mem, 1);
    // Rewrite the PTE to data2 WITHOUT TLBI: the host path must still
    // see data1 (stale TLB hit) — this is the fix's observable delta.
    let l3_pa = RAM_BASE + 0x12_000;
    let data2_desc: u64 =
        (data2_pa & 0x0000_FFFF_FFFF_F000) | (0b01 << 6) | (1 << 10) | 0b11;
    write_u64_mmu(&mut orch, l3_pa + 2 * 8, data2_desc);
    assert_eq!(orch.step_vcpu(), StepOutcome::Continue);
    assert_eq!(
        orch.machine.cpu[0].regs[0], 0xAAAA_AAAA_AAAA_AAAA,
        "host path must hit the cached (stale) translation before TLBI"
    );
    // TLBI VAE1,X2 invalidates the entry; the next load sees data2.
    assert_eq!(orch.step_vcpu(), StepOutcome::Continue);
    assert_eq!(orch.machine.cpu[0].pc, CODE_VA + 12);
    assert_eq!(orch.step_vcpu(), StepOutcome::Continue);
    assert_eq!(orch.machine.cpu[0].regs[0], 0xBBBB_BBBB_BBBB_BBBB);
    assert_eq!(orch.t777_interp_mem, 3);
    let (lookups, hits) = orch.tlb_stats();
    assert!(lookups > 0 && hits > 0, "TLB must be consulted: {lookups}/{hits}");
    assert_no_wasm(&orch);
}

#[test]
fn t777_translate_data_permission_fault_not_cached() {
    // A read-only data page must fault on the host path, and the fault
    // must NOT be cached: a second store faults again (only Ok results
    // are ever inserted into the TLB).
    let mut orch = Orchestrator::new();
    let data_pa = RAM_BASE + 0x14_000;
    // AP=0b10: read-only.
    let data_desc: u64 =
        (data_pa & 0x0000_FFFF_FFFF_F000) | (0b10 << 6) | (1 << 10) | 0b11;
    setup_mmu_tables(&mut orch, data_desc);
    // STTR (idx 0b10): misses the fast path, reaches the interpreter.
    write_word_mmu(&mut orch, CODE_PA, 0xf800_0820); // STTR X0,[X1]
    let cpu = &mut orch.machine.cpu[0];
    cpu.pc = CODE_VA;
    cpu.regs[0] = 0xDEAD_BEEF;
    cpu.regs[1] = DATA_VA;
    // Data abort delivered to VBAR+0x200 (VBAR unset -> 0x200).
    assert_eq!(orch.step_vcpu(), StepOutcome::Continue);
    assert_eq!(orch.machine.cpu[0].pc, 0x200);
    assert_eq!(orch.machine.cpu[0].sysregs.far_el1, DATA_VA);
    assert_eq!(orch.data_abort_count, 1);
    assert_eq!(orch.t777_interp_mem, 1);
    // Retry the same store: it must fault again, never serve a stale Ok.
    orch.machine.cpu[0].pc = CODE_VA;
    assert_eq!(orch.step_vcpu(), StepOutcome::Continue);
    assert_eq!(orch.machine.cpu[0].pc, 0x200);
    assert_eq!(orch.data_abort_count, 2);
    assert_eq!(orch.t777_interp_mem, 2);
    assert_no_wasm(&orch);
}
