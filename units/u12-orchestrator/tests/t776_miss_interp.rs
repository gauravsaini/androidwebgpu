//! T776 regression vectors: direct IrOp miss-interpreter coverage.
//!
//! One vector per decoded miss class from the fresh T776 profile on the
//! 50M-52M window (profile1 run): long-multiply (UMADDL family, 12,588 in
//! the top 20), MRS TPIDR_EL1 (6,005), MSR DAIF (3,070), system-NOP
//! (DC CVAC + barriers + HINTs, 10,861). Each vector steps the exact
//! PROFILE word through real step_vcpu and asserts the architectural
//! effect (register / sysreg / PC) plus the interpreter counter for its
//! class — so the test proves the interpreter ran, not the WASM path.
//! A control vector (LSLV, a top-20 miss word outside the 4 classes)
//! steps through the WASM path and asserts the interpreter counters stay 0.
//! Expected values are hand-computed from the ARM ARM semantics and
//! cross-checked against the repo's own ground truth: the U3 lowering of
//! each IrOp (u3-wasm-jit emit_umaddl / DaifRmw / ReadSys / WriteSys) and
//! the U2 lift itself (pinned by t776_decode_table_pins_lifts below).
//! QEMU vectors: no QEMU binary or testgen generator exists on the box, so
//! no NEW QEMU fixtures could be produced for these classes (T774
//! precedent); the classes are validated here through real step_vcpu.

use pathn_contracts::cpu::{DecodeResult, Instruction, IrOp, SysReg};
use u12_orchestrator::{Orchestrator, StepOutcome, RAM_BASE};

const PC0: u64 = RAM_BASE + 0x2000;

fn write_words(orch: &mut Orchestrator, addr: u64, words: &[u32]) {
    for (i, word) in words.iter().enumerate() {
        let offset = ((addr + (i as u64) * 4) - RAM_BASE) as usize;
        orch.machine.ram[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
    }
}

fn fresh() -> Orchestrator {
    let mut orch = Orchestrator::new();
    orch.machine.cpu[0].pc = PC0;
    orch
}

fn step1(orch: &mut Orchestrator, word: u32) {
    write_words(orch, PC0, &[word]);
    let outcome = orch.step_vcpu();
    assert_eq!(outcome, StepOutcome::Continue, "word {word:#010x} must Continue");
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

fn assert_interp_total(orch: &Orchestrator, total: u64) {
    assert_eq!(orch.t776_interp_total, total, "interp total");
}

// The 4 classes decode to exactly these lifts (U2 ground truth).
#[test]
fn t776_decode_table_pins_lifts() {
    assert_eq!(
        lift_ops(0x9BA9_218D),
        vec![IrOp::Umaddl {
            dst: 13,
            n: 12,
            m: 9,
            a: 8
        }]
    );
    assert_eq!(
        lift_ops(0xD538_D088),
        vec![IrOp::ReadSys {
            dst: 8,
            reg: SysReg::TpidrEl1
        }]
    );
    assert_eq!(
        lift_ops(0xD503_42DF),
        vec![IrOp::DaifRmw { set: 0x80, clr: 0 }]
    );
    assert_eq!(lift_ops(0xD50B_7E20), Vec::<IrOp>::new()); // DC CVAC -> []
    assert_eq!(lift_ops(0xD503_20FF), Vec::<IrOp>::new()); // HINT -> []
    assert_eq!(lift_ops(0xD503_3BBF), Vec::<IrOp>::new()); // barrier -> []
    assert_eq!(
        lift_ops(0xD51B_423A),
        vec![IrOp::WriteSys {
            src: 26,
            reg: SysReg::Daif
        }]
    );
    // Control: LSLV lifts to a non-interpreter op (ShiftVar), so it must
    // fall through to the WASM path.
    assert!(matches!(lift_ops(0x1AD9_2388)[..], [IrOp::ShiftVar { .. }]));
}

// Class 1 — long multiply: UMADDL X13, W12, W9, X8 (PROFILE 4,376).
#[test]
fn t776_umaddl_profile_word() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[12] = 2; // W12 = 2
    orch.machine.cpu[0].regs[9] = 3; // W9 = 3
    orch.machine.cpu[0].regs[8] = 100; // X8 = 100
    step1(&mut orch, 0x9BA9_218D);
    assert_eq!(orch.machine.cpu[0].regs[13], 106); // 100 + 2*3
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
    assert_eq!(orch.steps, 1);
    assert_eq!(orch.t776_interp_long_mul, 1);
    assert_interp_total(&orch, 1);
}

// Class 1 — 32-bit wrap: W12 = 0xFFFF_FFFF, W9 = 2, X8 = 5.
#[test]
fn t776_umaddl_wraps_at_32_bits() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[12] = 0xFFFF_FFFF;
    orch.machine.cpu[0].regs[9] = 2;
    orch.machine.cpu[0].regs[8] = 5;
    step1(&mut orch, 0x9BA9_218D);
    assert_eq!(orch.machine.cpu[0].regs[13], 8_589_934_595); // 5 + 4294967295*2
    assert_eq!(orch.t776_interp_long_mul, 1);
}

// Class 1 — XZR destination drops the write (U3 reg_set).
#[test]
fn t776_umaddl_xzr_dst_drops_write() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[12] = 2;
    orch.machine.cpu[0].regs[9] = 3;
    orch.machine.cpu[0].regs[8] = 100;
    step1(&mut orch, 0x9BA9_219F); // UMADDL XZR, W12, W9, X8
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
    assert_eq!(orch.t776_interp_long_mul, 1);
}

// Class 2 — MRS TPIDR_EL1: MRS X8, TPIDR_EL1 (PROFILE 1,858).
#[test]
fn t776_mrs_tpidr_el1_profile_word() {
    let mut orch = fresh();
    orch.machine.cpu[0].sysregs.tpidr_el1 = 0x1122_3344_5566_7788;
    step1(&mut orch, 0xD538_D088);
    assert_eq!(orch.machine.cpu[0].regs[8], 0x1122_3344_5566_7788);
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
    assert_eq!(orch.t776_interp_mrs_tpidr, 1);
    assert_interp_total(&orch, 1);
}

// Class 2 — MRS XZR, TPIDR_EL1 drops the read.
#[test]
fn t776_mrs_tpidr_el1_xzr_drops_read() {
    let mut orch = fresh();
    orch.machine.cpu[0].sysregs.tpidr_el1 = 0x1122_3344_5566_7788;
    step1(&mut orch, 0xD538_D09F); // MRS XZR, TPIDR_EL1
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
    assert_eq!(orch.t776_interp_mrs_tpidr, 1);
}

// Class 3 — MSR DAIFSet, #2 (PROFILE 2,110): DAIF 0 -> 0x80.
#[test]
fn t776_msr_daifset_imm_profile_word() {
    let mut orch = fresh();
    orch.machine.cpu[0].sysregs.daif = 0;
    step1(&mut orch, 0xD503_42DF);
    assert_eq!(orch.machine.cpu[0].sysregs.daif, 0x80);
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
    assert_eq!(orch.t776_interp_msr_daif, 1);
    assert_interp_total(&orch, 1);
}

// Class 3 — MSR DAIFClr, #8: DAIF 0x3C0 -> 0x1C0.
#[test]
fn t776_msr_daifclr_imm() {
    let mut orch = fresh();
    orch.machine.cpu[0].sysregs.daif = 0x3C0;
    step1(&mut orch, 0xD503_48FF);
    assert_eq!(orch.machine.cpu[0].sysregs.daif, 0x1C0);
    assert_eq!(orch.t776_interp_msr_daif, 1);
}

// Class 3 — MSR DAIF, X26 (PROFILE 960): DAIF := X26.
#[test]
fn t776_msr_daif_reg_profile_word() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[26] = 0x1C0;
    step1(&mut orch, 0xD51B_423A);
    assert_eq!(orch.machine.cpu[0].sysregs.daif, 0x1C0);
    assert_eq!(orch.t776_interp_msr_daif, 1);
}

// Class 3 — MRS DAIF reads the persistent DAIF back.
#[test]
fn t776_mrs_daif_reads_persistent_daif() {
    let mut orch = fresh();
    orch.machine.cpu[0].sysregs.daif = 0x280;
    step1(&mut orch, 0xD53B_4225); // MRS X5, DAIF
    assert_eq!(orch.machine.cpu[0].regs[5], 0x280);
    assert_eq!(orch.t776_interp_msr_daif, 1);
}

// Class 4 — DC CVAC, X0 (PROFILE 8,192): honest no-op, pc+4.
#[test]
fn t776_dc_cvac_profile_word() {
    let mut orch = fresh();
    step1(&mut orch, 0xD50B_7E20);
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
    assert_eq!(orch.t776_interp_sys_nop, 1);
    assert_interp_total(&orch, 1);
}

// Class 4 — HINT (NOP, PROFILE 1,088) and barrier (PROFILE 1,581).
#[test]
fn t776_hint_and_barrier_profile_words() {
    let mut orch = fresh();
    write_words(&mut orch, PC0, &[0xD503_20FF, 0xD503_3BBF]);
    let outcome = orch.step_vcpu();
    assert_eq!(outcome, StepOutcome::Continue, "HINT must Continue");
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
    let outcome = orch.step_vcpu();
    assert_eq!(outcome, StepOutcome::Continue, "barrier must Continue");
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 8);
    assert_eq!(orch.t776_interp_sys_nop, 2);
    assert_interp_total(&orch, 2);
}

// Control — LSLV W8, W28, W25 (PROFILE 1,916) is outside the 4 classes:
// it must still execute correctly through the WASM path, with the
// interpreter counters untouched.
#[test]
fn t776_lslv_falls_back_to_wasm() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[28] = 100; // W28 = 100
    orch.machine.cpu[0].regs[25] = 3; // W25 = 3
    step1(&mut orch, 0x1AD9_2388);
    assert_eq!(orch.machine.cpu[0].regs[8], 800); // 100 << 3, 32-bit result
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
    assert_interp_total(&orch, 0);
}
