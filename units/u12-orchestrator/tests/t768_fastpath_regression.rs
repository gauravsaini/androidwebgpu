//! T768 regression vectors: native fast-path coverage added in Step 3.
//!
//! One vector group per new `execute_arm64` section (§10–§23), in profile
//! frequency order. §10–§20 cover the 0–10M sort region; §21–§23 cover the
//! 50M–52M boot-valley top misses (NOP, MRS, LD/ST register-offset). Expected values are hand-computed from the ARM ARM
//! semantics and cross-checked against the repo's own ground truth: the U3
//! lowering of `IrOp::Bitfield` (u3-wasm-jit) for §12, and
//! `decode_logical_immediate` (u12 arm64.rs) for §14. Where the profile
//! top-20 words exist, the exact profile word is used (marked PROFILE).
//! The B/BL/CBZ/CBNZ/LDR-imm/STR-imm classes are additionally covered by
//! the existing QEMU-oracle fixtures via `testgen_vectors` (b_imm, bl_imm,
//! cbz, cbnz, ldr_imm, str_imm) — run that suite too.
//!
//! Run single-threaded when checking the profile-counter test:
//! `cargo test -p u12-orchestrator --test t768_fastpath_regression -- --test-threads=1`

use u12_orchestrator::{Orchestrator, StepOutcome, RAM_BASE};

const PC0: u64 = RAM_BASE + 0x2000;
const DATA: u64 = RAM_BASE + 0x3000;

fn write_words(orch: &mut Orchestrator, addr: u64, words: &[u32]) {
    for (i, word) in words.iter().enumerate() {
        let offset = ((addr + (i as u64) * 4) - RAM_BASE) as usize;
        orch.machine.ram[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
    }
}

fn write_mem(orch: &mut Orchestrator, addr: u64, bytes: &[u8]) {
    let off = (addr - RAM_BASE) as usize;
    orch.machine.ram[off..off + bytes.len()].copy_from_slice(bytes);
}

fn read_mem(orch: &Orchestrator, addr: u64, len: usize) -> Vec<u8> {
    let off = (addr - RAM_BASE) as usize;
    orch.machine.ram[off..off + len].to_vec()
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

// §10 — RET / BLR / BR (PROFILE words).
#[test]
fn t768_ret_profile_word() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[30] = 0x4000_8000;
    step1(&mut orch, 0xD65F_03C0); // RET (144,101 in profile)
    assert_eq!(orch.machine.cpu[0].pc, 0x4000_8000);
}

#[test]
fn t768_ret_x1() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[1] = 0x4000_9000;
    step1(&mut orch, 0xD65F_0020); // RET x1
    assert_eq!(orch.machine.cpu[0].pc, 0x4000_9000);
}

#[test]
fn t768_blr_profile_words() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[19] = 0x4000_8000;
    step1(&mut orch, 0xD63F_0260); // BLR x19 (95,216 in profile)
    assert_eq!(orch.machine.cpu[0].pc, 0x4000_8000);
    assert_eq!(orch.machine.cpu[0].regs[30], PC0 + 4);
    let mut orch = fresh();
    orch.machine.cpu[0].regs[24] = 0x4000_8100;
    step1(&mut orch, 0xD63F_0300); // BLR x24 (47,558 in profile)
    assert_eq!(orch.machine.cpu[0].pc, 0x4000_8100);
    assert_eq!(orch.machine.cpu[0].regs[30], PC0 + 4);
}

#[test]
fn t768_br_x5() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[5] = 0x4000_8000;
    step1(&mut orch, 0xD61F_00A0); // BR x5
    assert_eq!(orch.machine.cpu[0].pc, 0x4000_8000);
    // LR untouched by BR.
    assert_eq!(orch.machine.cpu[0].regs[30], 0);
}

// §11 — LDR/STR unsigned immediate, non-SP base, W/X (PROFILE words).
#[test]
fn t768_ldr_x_profile_words() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[0] = DATA;
    orch.machine.cpu[0].regs[1] = DATA;
    write_mem(&mut orch, DATA + 16, &0x1122_3344_5566_7788u64.to_le_bytes());
    step1(&mut orch, 0xF940_0808); // LDR x8, [x0, #16] (95,216 in profile)
    assert_eq!(orch.machine.cpu[0].regs[8], 0x1122_3344_5566_7788);
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
}

#[test]
fn t768_ldr_x9_second_word() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[1] = DATA;
    write_mem(&mut orch, DATA + 16, &0xAABB_CCDD_EEFF_0011u64.to_le_bytes());
    step1(&mut orch, 0xF940_0829); // LDR x9, [x1, #16]
    assert_eq!(orch.machine.cpu[0].regs[9], 0xAABB_CCDD_EEFF_0011);
}

#[test]
fn t768_str_x_and_ldr_w() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[1] = DATA;
    orch.machine.cpu[0].regs[9] = 0xDEAD_BEEF_CAFE_BABE;
    step1(&mut orch, 0xF900_0429); // STR x9, [x1, #8]
    assert_eq!(
        read_mem(&orch, DATA + 8, 8),
        0xDEAD_BEEF_CAFE_BABE_u64.to_le_bytes()
    );
    let mut orch = fresh();
    orch.machine.cpu[0].regs[0] = DATA;
    write_mem(&mut orch, DATA + 16, &0xAABB_CCDDu32.to_le_bytes());
    step1(&mut orch, 0xB940_1008); // LDR w8, [x0, #16] (0xB9400808 encodes #8; profile 0xB9401408 is #20)
    assert_eq!(orch.machine.cpu[0].regs[8], 0xAABB_CCDD);
}

#[test]
fn t768_ldrsw_sign_extends() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[0] = DATA;
    write_mem(&mut orch, DATA + 8, &0xFFFF_8000u32.to_le_bytes());
    step1(&mut orch, 0xB980_0808); // LDRSW x8, [x0, #8] (0xB9800408 encodes #4)
    assert_eq!(orch.machine.cpu[0].regs[8], 0xFFFF_FFFF_FFFF_8000);
}

#[test]
fn t768_str_w_profile_word() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[2] = DATA;
    orch.machine.cpu[0].regs[8] = 0x1234_5678;
    step1(&mut orch, 0xB900_0048); // STR w8, [x2] (1,410 in profile)
    assert_eq!(read_mem(&orch, DATA, 4), 0x1234_5678u32.to_le_bytes());
}

// §12 — bitfield (U3-lowering cross-checked values).
#[test]
fn t768_ubfm_profile_word() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[27] = 0xAABB_CCDD;
    step1(&mut orch, 0x531F_7B68); // UBFM w8, w27, #31, #30 (39,454 in profile)
    assert_eq!(orch.machine.cpu[0].regs[8], 0x5577_99BA);
}

#[test]
fn t768_lsl_and_asr_aliases() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[9] = 0x1122_3344_5566_7788;
    step1(&mut orch, 0xD37C_ED28); // LSL x8, x9, #4 (UBFM #60, #59)
    assert_eq!(orch.machine.cpu[0].regs[8], 0x1223_3445_5667_7880);
    let mut orch = fresh();
    orch.machine.cpu[0].regs[9] = 0xF000_0000_0000_0000;
    step1(&mut orch, 0x9344_FD28); // ASR x8, x9, #4 (SBFM #4, #63) (13,317 in profile family)
    assert_eq!(orch.machine.cpu[0].regs[8], 0xFF00_0000_0000_0000);
}

#[test]
fn t768_sbfm_profile_word() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[28] = 0xFFFF_FFFF_8000_0000;
    step1(&mut orch, 0x9340_7F97); // SBFM x23, x28, #0, #31 (13,317 in profile)
    assert_eq!(orch.machine.cpu[0].regs[23], 0xFFFF_FFFF_8000_0000);
}

#[test]
fn t768_bfm_bfxil() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[8] = 0xFFFF_0000_FFFF_0000;
    orch.machine.cpu[0].regs[9] = 0xFF;
    step1(&mut orch, 0xB344_2D28); // BFM x8, x9, #4, #11 (= BFXIL #4, #8)
    assert_eq!(orch.machine.cpu[0].regs[8], 0xFFFF_0000_FFFF_000F);
}

#[test]
fn t768_ubfm_uxtb_alias() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[9] = 0x1234_5678;
    step1(&mut orch, 0x5300_1D28); // UBFM w8, w9, #0, #7 (= UXTB)
    assert_eq!(orch.machine.cpu[0].regs[8], 0x78);
}

// §13 — B / BL (PROFILE words).
#[test]
fn t768_b_bl_profile_words() {
    let mut orch = fresh();
    step1(&mut orch, 0x1400_0002); // B #8 (40,971 in profile)
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 8);
    let mut orch = fresh();
    step1(&mut orch, 0x97FF_FFE8); // BL #-96 (real BL word; profile 0x17FFFFE8 is B #-96)
    assert_eq!(orch.machine.cpu[0].pc, PC0.wrapping_sub(96));
    assert_eq!(orch.machine.cpu[0].regs[30], PC0 + 4);
    let mut orch = fresh();
    step1(&mut orch, 0x97FF_FFDB); // BL #-148 (real BL word; profile 0x17FFFFDB is B #-148)
    assert_eq!(orch.machine.cpu[0].pc, PC0.wrapping_sub(148));
    assert_eq!(orch.machine.cpu[0].regs[30], PC0 + 4);
}

// §14 — logical immediate AND/ORR/EOR (PROFILE words).
#[test]
fn t768_logical_imm_profile_words() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[8] = 0xFFFF_FFFF_FFFF_FFFF;
    step1(&mut orch, 0x9240_7908); // AND x8, x8, #0x7FFFFFFF (4,113; N=1: single 64-bit element, 31 ones)
    assert_eq!(orch.machine.cpu[0].regs[8], 0x7FFF_FFFF);
    let mut orch = fresh();
    orch.machine.cpu[0].regs[25] = 0xFFFF_FFFF_FFFF_FFFF;
    step1(&mut orch, 0x9240_7B3A); // AND x26, x25, #same (3,768; N=1)
    assert_eq!(orch.machine.cpu[0].regs[26], 0x7FFF_FFFF);
    let mut orch = fresh();
    orch.machine.cpu[0].regs[9] = 0;
    step1(&mut orch, 0xB200_3D28); // ORR x8, x9, #0x0000FFFF0000FFFF
    assert_eq!(orch.machine.cpu[0].regs[8], 0x0000_FFFF_0000_FFFF);
    let mut orch = fresh();
    orch.machine.cpu[0].regs[9] = 0xFFFF_FFFF_FFFF_FFFF;
    step1(&mut orch, 0xD200_3D28); // EOR x8, x9, #0x0000FFFF0000FFFF
    assert_eq!(orch.machine.cpu[0].regs[8], 0xFFFF_0000_FFFF_0000);
}

// §15 — DC ZVA (PROFILE word).
#[test]
fn t768_dc_zva_profile_word() {
    let mut orch = fresh();
    write_mem(&mut orch, DATA, &[0xAA; 64]);
    write_mem(&mut orch, DATA + 64, &[0xBB; 64]);
    orch.machine.cpu[0].regs[8] = DATA + 8; // unaligned: must align down
    step1(&mut orch, 0xD50B_7428); // DC ZVA, x8 (7,409 in profile)
    assert_eq!(read_mem(&orch, DATA, 64), vec![0u8; 64]);
    assert_eq!(read_mem(&orch, DATA + 64, 64), vec![0xBB; 64]);
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
}

// §16 — MOV wide (PROFILE word).
#[test]
fn t768_mov_wide() {
    let mut orch = fresh();
    step1(&mut orch, 0xD282_4688); // MOVZ x8, #0x1234
    assert_eq!(orch.machine.cpu[0].regs[8], 0x1234);
    let mut orch = fresh();
    orch.machine.cpu[0].regs[8] = 0x1234;
    step1(&mut orch, 0xF2B5_79A8); // MOVK x8, #0xABCD, LSL #16
    assert_eq!(orch.machine.cpu[0].regs[8], 0xABCD_1234);
    let mut orch = fresh();
    step1(&mut orch, 0x9280_0008); // MOVN x8, #0
    assert_eq!(orch.machine.cpu[0].regs[8], 0xFFFF_FFFF_FFFF_FFFF);
    let mut orch = fresh();
    step1(&mut orch, 0x5280_0128); // MOVZ w8, #0x9 (2,645 in profile)
    assert_eq!(orch.machine.cpu[0].regs[8], 0x9);
}

// §17 — CBZ / CBNZ.
#[test]
fn t768_cbz_cbnz() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[1] = 0;
    step1(&mut orch, 0x3400_0041); // CBZ x1, #8 — taken
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 8);
    let mut orch = fresh();
    orch.machine.cpu[0].regs[1] = 5;
    step1(&mut orch, 0x3400_0041); // CBZ x1, #8 — not taken
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
    let mut orch = fresh();
    orch.machine.cpu[0].regs[2] = 0;
    step1(&mut orch, 0x3500_0062); // CBNZ w2, #12 — not taken (w2 == 0)
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
    let mut orch = fresh();
    orch.machine.cpu[0].regs[2] = 0x1_0000_0001; // low 32 bits nonzero
    step1(&mut orch, 0x3500_0062); // CBNZ w2, #12 — taken
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 12);
}

// §18 — LDP / STP, non-SP base.
#[test]
fn t768_ldp_stp() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[0] = DATA;
    write_mem(&mut orch, DATA + 16, &0x1111_2222_3333_4444u64.to_le_bytes());
    write_mem(&mut orch, DATA + 24, &0x5555_6666_7777_8888u64.to_le_bytes());
    step1(&mut orch, 0xA941_2408); // LDP x8, x9, [x0, #16]
    assert_eq!(orch.machine.cpu[0].regs[8], 0x1111_2222_3333_4444);
    assert_eq!(orch.machine.cpu[0].regs[9], 0x5555_6666_7777_8888);
    let mut orch = fresh();
    orch.machine.cpu[0].regs[1] = DATA + 16;
    orch.machine.cpu[0].regs[8] = 0xAAAA_BBBB_CCCC_DDDD;
    orch.machine.cpu[0].regs[9] = 0x1111_2222_3333_4444;
    step1(&mut orch, 0xA93F_2428); // STP x8, x9, [x1, #-16]
    assert_eq!(
        read_mem(&orch, DATA, 8),
        0xAAAA_BBBB_CCCC_DDDD_u64.to_le_bytes()
    );
    assert_eq!(
        read_mem(&orch, DATA + 8, 8),
        0x1111_2222_3333_4444_u64.to_le_bytes()
    );
    let mut orch = fresh();
    orch.machine.cpu[0].regs[0] = DATA;
    write_mem(&mut orch, DATA + 8, &0xDEAD_BEEFu32.to_le_bytes());
    write_mem(&mut orch, DATA + 12, &0xCAFE_F00Du32.to_le_bytes());
    step1(&mut orch, 0x2941_2408); // LDP w8, w9, [x0, #8] (0x2940A408 encodes #4)
    assert_eq!(orch.machine.cpu[0].regs[8], 0xDEAD_BEEF);
    assert_eq!(orch.machine.cpu[0].regs[9], 0xCAFE_F00D);
}

// §19 — ADR / ADRP.
#[test]
fn t768_adr_adrp() {
    let mut orch = fresh();
    step1(&mut orch, 0x1000_0808); // ADR x8, #0x100
    assert_eq!(orch.machine.cpu[0].regs[8], PC0 + 0x100);
    let mut orch = fresh();
    step1(&mut orch, 0xB000_0008); // ADRP x8, #0x1000
    assert_eq!(orch.machine.cpu[0].regs[8], (PC0 & !0xFFF) + 0x1000);
}

// §20 — LDUR / STUR, non-SP base, W/X.
#[test]
fn t768_ldur_stur() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[0] = DATA + 8;
    write_mem(&mut orch, DATA, &0x0123_4567_89AB_CDEFu64.to_le_bytes());
    step1(&mut orch, 0xF85F_8008); // LDUR x8, [x0, #-8]
    assert_eq!(orch.machine.cpu[0].regs[8], 0x0123_4567_89AB_CDEF);
    let mut orch = fresh();
    orch.machine.cpu[0].regs[1] = DATA;
    orch.machine.cpu[0].regs[8] = 0xCAFEBABE;
    step1(&mut orch, 0xB800_4C28); // STUR w8, [x1, #4]!
    assert_eq!(read_mem(&orch, DATA + 4, 4), 0xCAFE_BABEu32.to_le_bytes());
    assert_eq!(orch.machine.cpu[0].regs[1], DATA + 4);
}

// §21 — NOP (HINT #0, exact word).
#[test]
fn t768_nop() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[8] = 0x1122_3344_5566_7788;
    step1(&mut orch, 0xD503_201F); // NOP (86,956 in valley profile)
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
    assert_eq!(orch.machine.cpu[0].regs[8], 0x1122_3344_5566_7788);
}

// §22 — MRS/MSR whitelist (valley words).
#[test]
fn t768_mrs_valley_words() {
    // T781b: TPIDR_EL0 / TPIDRRO_EL0 are stateful now (were constant 0 /
    // no-op). MSR stores, MRS reads the stored value back.
    let mut orch = fresh();
    orch.machine.cpu[0].sysregs.tpidr_el0 = 0x1122_3344_5566_7788;
    step1(&mut orch, 0xD53B_D049); // MRS x9, TPIDR_EL0 -> stored value
    assert_eq!(orch.machine.cpu[0].regs[9], 0x1122_3344_5566_7788);
    let mut orch = fresh();
    orch.machine.cpu[0].regs[8] = 0x1122_3344_5566_7788;
    step1(&mut orch, 0xD51B_D068); // MSR TPIDRRO_EL0, x8 (persistent store)
    assert_eq!(
        orch.machine.cpu[0].sysregs.tpidrro_el0,
        0x1122_3344_5566_7788
    );
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
    let mut orch = fresh();
    orch.machine.cpu[0].regs[8] = 0x1122_3344_5566_7788;
    step1(&mut orch, 0xD51B_D048); // MSR TPIDR_EL0, x8 (persistent store)
    assert_eq!(
        orch.machine.cpu[0].sysregs.tpidr_el0,
        0x1122_3344_5566_7788
    );
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
    let mut orch = fresh();
    orch.machine.cpu[0].sysregs.sp_el0 = 0xFFFF_FFFF_8000_1234;
    step1(&mut orch, 0xD538_4116); // MRS x22, SP_EL0 (43,479 in valley)
    assert_eq!(orch.machine.cpu[0].regs[22], 0xFFFF_FFFF_8000_1234);
    let mut orch = fresh();
    orch.machine.cpu[0].sysregs.sp_el0 = 0x4000_3000;
    step1(&mut orch, 0xD538_4108); // MRS x8, SP_EL0
    assert_eq!(orch.machine.cpu[0].regs[8], 0x4000_3000);
    let mut orch = fresh();
    orch.machine.cpu[0].regs[8] = 0x4000_3000;
    step1(&mut orch, 0xD518_4108); // MSR SP_EL0, x8 (persistent store)
    assert_eq!(orch.machine.cpu[0].sysregs.sp_el0, 0x4000_3000);
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
}

// §23 — LDR/STR register offset (valley words + option variants).
#[test]
fn t768_ld_st_reg_offset() {
    let mut orch = fresh();
    orch.machine.cpu[0].regs[19] = DATA;
    orch.machine.cpu[0].regs[8] = 16;
    write_mem(&mut orch, DATA + 16, &0x1122_3344_5566_7788u64.to_le_bytes());
    step1(&mut orch, 0xF868_6A68); // LDR x8, [x19, x8] (43,479 in valley)
    assert_eq!(orch.machine.cpu[0].regs[8], 0x1122_3344_5566_7788);
    let mut orch = fresh();
    orch.machine.cpu[0].regs[8] = DATA;
    orch.machine.cpu[0].regs[10] = 8;
    orch.machine.cpu[0].regs[9] = 0xDEAD_BEEF_CAFE_BABE;
    step1(&mut orch, 0xF82A_6909); // STR x9, [x8, x10] (43,478 in valley)
    assert_eq!(
        read_mem(&orch, DATA + 8, 8),
        0xDEAD_BEEF_CAFE_BABE_u64.to_le_bytes()
    );
    let mut orch = fresh();
    orch.machine.cpu[0].regs[10] = DATA;
    orch.machine.cpu[0].regs[9] = 0xFFFF_FFFF_FFFF_FFF8; // W9 = -8 (SXTW)
    write_mem(&mut orch, DATA - 64, &0xAABB_CCDD_EEFF_0011u64.to_le_bytes());
    step1(&mut orch, 0xF869_D949); // LDR x9, [x10, w9, SXTW #3] (U2 comment word)
    assert_eq!(orch.machine.cpu[0].regs[9], 0xAABB_CCDD_EEFF_0011);
    let mut orch = fresh();
    orch.machine.cpu[0].regs[10] = DATA;
    orch.machine.cpu[0].regs[5] = 0xFFFF_FFFF_0000_0002; // W5 = 2 (UXTW)
    write_mem(&mut orch, DATA + 16, &0x0123_4567_89AB_CDEFu64.to_le_bytes());
    step1(&mut orch, 0xF865_5949); // LDR x9, [x10, w5, UXTW #3] (T792: was 0xF865_5149, bits[11:10]=00 not 10; assembler-verified f8655949. The old word is in LSE-atomic space and is now claimed by the LDSMIN executor.)
    assert_eq!(orch.machine.cpu[0].regs[9], 0x0123_4567_89AB_CDEF);
    let mut orch = fresh();
    orch.machine.cpu[0].regs[0] = DATA;
    orch.machine.cpu[0].regs[1] = 8;
    write_mem(&mut orch, DATA + 8, &0xFFFF_8000u32.to_le_bytes());
    step1(&mut orch, 0xB8A1_6808); // LDRSW x8, [x0, x1] (T792: was 0xB8A1_6008, bits[11:10]=00; assembler-verified b8a16808)
    assert_eq!(orch.machine.cpu[0].regs[8], 0xFFFF_FFFF_FFFF_8000);
    let mut orch = fresh();
    step1(&mut orch, 0xF8A0_6800); // PRFM [x0, x0] (register, no-op; T792 assembler-verified f8a06800)
    assert_eq!(orch.machine.cpu[0].pc, PC0 + 4);
}

// Fast-path-taken proof: with T768_PROFILE set, the new sections must
// increment fast_hit (not miss) for one word of each class.
#[test]
fn t768_profile_counters_prove_fast_path() {
    std::env::set_var("T768_PROFILE", "1");
    let mut orch = fresh();
    orch.machine.cpu[0].regs[0] = DATA;
    orch.machine.cpu[0].regs[1] = DATA;
    orch.machine.cpu[0].regs[2] = DATA;
    orch.machine.cpu[0].regs[8] = 0x1122_3344_5566_7788;
    orch.machine.cpu[0].regs[9] = 0xAABB_CCDD_EEFF_0011;
    orch.machine.cpu[0].regs[19] = 0x4000_8000;
    orch.machine.cpu[0].regs[25] = 0xFFFF_FFFF_FFFF_FFFF;
    orch.machine.cpu[0].regs[27] = 0xAABB_CCDD;
    write_mem(&mut orch, DATA + 16, &0x1122_3344_5566_7788u64.to_le_bytes());
    let h0 = orch.t768_fast_hit;
    let m0 = orch.t768_miss;
    // RET, BLR, LDR-imm, UBFM, AND-imm, B, MOVZ, CBZ, LDP, ADR, LDUR.
    for word in [
        0xD65F_03C0u32, 0xD63F_0260, 0xF940_0808, 0x531F_7B68, 0x9240_7908, 0x1400_0002,
        0xD282_4688, 0x3400_0041, 0xA941_2408, 0x1000_0808, 0xF85F_8008,
    ] {
        // Each word is stepped from its own fresh PC0 except the branches,
        // which move PC away — reset PC before each word.
        orch.machine.cpu[0].pc = PC0;
        write_words(&mut orch, PC0, &[word]);
        let outcome = orch.step_vcpu();
        assert_eq!(outcome, StepOutcome::Continue, "word {word:#010x}");
    }
    // Valley classes (S21-S23): LDR register-offset, NOP, MSR TPIDR_EL0.
    // (Reg-offset first: it reads x8=16 before MRS overwrites x8 with 0.)
    orch.machine.cpu[0].regs[19] = DATA;
    orch.machine.cpu[0].regs[8] = 16;
    for word in [0xF868_6A68u32, 0xD503_201F, 0xD51B_D048] {
        orch.machine.cpu[0].pc = PC0;
        write_words(&mut orch, PC0, &[word]);
        let outcome = orch.step_vcpu();
        assert_eq!(outcome, StepOutcome::Continue, "word {word:#010x}");
    }
    assert_eq!(orch.t768_miss, m0, "new-class words must not miss");
    assert_eq!(orch.t768_fast_hit, h0 + 14, "14 new-class words must hit");
}
