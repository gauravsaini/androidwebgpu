//! T781c — AdvSIMD integer batch + scalar FP (expert #33/#34).
//!
//! ONE module behind ONE guard at the bottom of `execute_arm64` (expert
//! review #33, 2026-12-01 ~07:36 AEDT). This module is the ONLY place the
//! T781c batch lives: no contracts / U1 / U2 / U3 / WASM IR plumbing.
//! `execute_arm64` runs before U1/U2/U3 on both native and wasm32, so the
//! u12 fast path covers both backends. The U2 `R_FP_*` trap arms are left
//! untouched — any word this module declines (`None`) still falls through
//! to §24 / U1 exactly as before.
//!
//! Expert #34 (2026-12-01 ~08:40 AEDT) scope: Tier-1 batch first (guard,
//! 155 MOVI forms, Tier-1 AdvSIMD, core scalar FP). CAS/LSE are NOT
//! implemented here — ZERO inline (non-helper) CAS/LSE sites in either
//! Bionic binary (prep findings 07:58 + Bionic addendum 08:08 §5c); the
//! 13 PCs in addendum §5c get tripwires only (Step 5), and CAS/LSE words
//! fall through to the U1/U2 traps. Bionic-only gap ops (UMOV 118, TBL 13,
//! LD2 1, LD1R 14, DUP-general-Q0 12, DUP-element 10) are SECOND PASS,
//! added only if the Step 5 survey boots show them executing. SMOV/INS
//! have zero static instances — nothing to implement.
//!
//! Ground truth for every mask and vector: `aarch64-linux-gnu-as` +
//! `objdump` on the box (`t781c/work/asm-check.s`, `asm-variants.s`,
//! `asm-movi-d.s`, `asm-fpimm.s`) and `simd-batch-spec.md` §4/§5/§7.
//! Vectors were recomputed in Python; where the spec's printed vector
//! disagrees with the recomputation (CMEQ-reg, CMHS, AND-parenthetical)
//! the recomputed value is used and the deviation is recorded in the
//! findings.
//!
//! ARM rules applied throughout (verified against the ARM ARM, not the
//! spec's prose where the two conflict):
//! * A write to a 64-bit (Q=0) AdvSIMD/FP destination zeroes bits[127:64]
//!   (`V{datasize}` write). The spec §4 preamble says D-form ops
//!   "preserve the upper 64 bits" — that is wrong; fileformats/ARM ARM:
//!   "A write to a 64-bit vector clears the top half of the V register".
//!   Scalar FP writes zero the upper bits (S: bits[127:32]=0).
//! * ADDV zeroes bits[127:esize] (spec §4b "confirm" note — confirmed:
//!   ADDV writes `V{esize}`, the rest is zero).
//! * SHRN/SHRN2: the source is always the full 128-bit register; SHRN
//!   writes the narrowed result to the LOW half (upper zeroed), SHRN2 to
//!   the HIGH half (low half preserved).

use crate::arm64::{condition_holds, FLAG_C, FLAG_N, FLAG_V, FLAG_Z, FLAGS_NZCV_MASK};
use crate::{is_kernel_text_va, HaltReason, Orchestrator};
use pathn_contracts::cpu::Access;

// ---------------------------------------------------------------------------
// §5 mask-collision guard (shared by §24b/§24d and this module).
// ---------------------------------------------------------------------------

/// T781c §5 guard: the unscaled LDUR/STUR arms may only claim a word when
/// bits[11:10]==00 (unscaled) AND bit21==0 (not register-offset). Pre-index
/// (11), post-index (01) and reg-offset (bit21=1) forms must fall through
/// to a loud Illegal halt, never to a wrong-address store.
#[inline]
pub fn simd_unscaled_guard_ok(word: u32) -> bool {
    (word >> 10) & 0x3 == 0 && (word >> 21) & 1 == 0
}

/// Single SIMD/FP bitmask guard (expert #33): true iff `word` belongs to
/// an encoding class this module implements. Deliberately broad at the
/// class level — `fp_simd_exec` still returns `None` for sub-forms it
/// does not implement, so the caller falls through to §24 / U1.
pub fn is_fp_simd_word(word: u32) -> bool {
    // MOVI extensions (§7 census: 155 forms).
    if (word & 0xFF00_0C00) == 0x4F00_0400 && ((word >> 12) & 0xF) == 0xA {
        return true;
    }
    if (word & 0xFF00_FC00) == 0x6F00_E400 {
        return true;
    }
    if (word & 0xFF00_0C00) == 0x0F00_0400 {
        return true;
    }
    if (word & 0xFF00_FC00) == 0x2F00_E400 {
        return true;
    }
    // Scalar FP data-processing (FADD/FSUB/FMUL/FDIV/FCMP/SCVTF/UCVTF/
    // FCVT/FCVTZS/FCVTZU/FCSEL/FABS/FNEG/FMOV/FMOV-imm): bits[30:23] =
    // 00111100, sf in bit31.
    if (word & 0x7F80_0000) == 0x1E00_0000 {
        return true;
    }
    // AdvSIMD three-register-same / one-source class (CNT/ADDV/CMEQ/CMHS/
    // UMAXP/UMINP/DUP-element/UZP/ZIP/logic/EXT): bit31==0, bits[28:24]
    // == 01110. Also matches DUP-general (§24) — exec declines it.
    if (word & 0x8000_0000) == 0 && (word >> 24) & 0x1F == 0x0E {
        return true;
    }
    // AdvSIMD shift-by-immediate class (SHL/USHR/SHRN): bit31==0,
    // bits[28:24] == 01111. Also matches MOVI — exec declines it.
    if (word & 0x8000_0000) == 0 && (word >> 24) & 0x1F == 0x0F {
        return true;
    }
    // LD1/LD4 (multiple-structure): T782 EL1 lane widens the mask to
    // the whole class, (word & 0xBF200000) == 0x0C000000 (bit31==0,
    // bits[29:24]==001100, bit21==0). The old mask required bit23==0
    // AND Rm==0, so it routed only no-post-index loads: all three PFR0
    // post-index words missed it, and ST1 could never reach fp_ld_multi
    // (no fp_st_multi existed).
    if (word & 0xBF20_0000) == 0x0C00_0000 {
        return true;
    }
    // LD1R / LD1 (single structure, T782 Step 1c build #3):
    // bits[29:24]==001101, bit21==0. The multi-structure mask above
    // excludes this class by the class bits (assembler-verified).
    if (word & 0xBF20_0000) == 0x0D00_0000 {
        return true;
    }
    // AdvSIMD scalar copy class (DUP scalar element): bits[28:24] ==
    // 11110. The word never reaches fp_simd_3reg (class 0x0E), so it
    // needs its own dispatch site; see fp_scalar_dup.
    if (word & 0x8000_0000) == 0 && (word >> 24) & 0x1F == 0x1E {
        return true;
    }
    // LDP/STP D pairs: top byte 0x6C/0x6D (bits[31:30]==01, V==1).
    // Q pairs are 0xAC/0xAD and stay on the U2 path.
    if (word & 0xFF00_0000) == 0x6C00_0000 || (word & 0xFF00_0000) == 0x6D00_0000 {
        return true;
    }
    // No CAS/LSE arms (expert #34): zero inline sites in either Bionic
    // binary — CAS/LDADD-family words fall through to the U1/U2 traps.
    // Unscaled LD/ST class (collision forms): bits[29:24] == 111100.
    // Exec claims only mode!=00 / reg-offset forms; plain LDUR/STUR
    // returns None and falls through to §24 (which applies the §5 guard).
    if (word >> 24) & 0x3F == 0x3C {
        return true;
    }
    // T782 Step 1b: SIMD&FP single load/store, unsigned-immediate
    // class (bits[29:24] == 111101). Exec claims only the B/H forms;
    // Q/D/S decline here and still execute via §24d. Unallocated
    // Q-forms (opc 10/11 with size != 00) also decline (loud U1 halt).
    if (word >> 24) & 0x3F == 0x3D {
        return true;
    }
    // T782 Step 1b: AdvSIMD pair load/store, Q form (top byte 0xAC /
    // 0xAD). Exec claims only the SP-base (Rn == 31) forms, which U2
    // traps (R_LS_SP); every other pair declines and stays on the U2
    // pair lift (T631).
    if (word & 0xFF00_0000) == 0xAC00_0000 || (word & 0xFF00_0000) == 0xAD00_0000 {
        return true;
    }
    false
}

// ---------------------------------------------------------------------------
// Small state helpers (all operate on cpu[0], the single vCPU).
// ---------------------------------------------------------------------------

impl Orchestrator {
    #[inline]
    fn q128(&self, r: usize) -> u128 {
        let q = self.machine.cpu[0].qregs[r];
        (q[0] as u128) | ((q[1] as u128) << 64)
    }

    #[inline]
    fn set_q128(&mut self, r: usize, v: u128) {
        self.machine.cpu[0].qregs[r] = [v as u64, (v >> 64) as u64];
    }

    /// D-form write: low 64 bits set, upper 64 zeroed (ARM `V{64}` rule).
    #[inline]
    fn set_q64(&mut self, r: usize, v: u64) {
        self.machine.cpu[0].qregs[r] = [v, 0];
    }

    /// General-purpose read: r31 is SP (64-bit) / WZR=0 (32-bit).
    #[inline]
    fn read_gp(&self, r: usize, is64: bool) -> u64 {
        if r == 31 {
            if is64 {
                self.machine.cpu[0].sp
            } else {
                0
            }
        } else if is64 {
            self.machine.cpu[0].regs[r]
        } else {
            self.machine.cpu[0].regs[r] as u32 as u64
        }
    }

    /// General-purpose write: r31 is SP (64-bit) / dropped (32-bit).
    #[inline]
    fn write_gp(&mut self, r: usize, v: u64, is64: bool) {
        if r == 31 {
            if is64 {
                self.machine.cpu[0].sp = v;
            }
        } else if is64 {
            self.machine.cpu[0].regs[r] = v;
        } else {
            self.machine.cpu[0].regs[r] = v as u32 as u64;
        }
    }

    #[inline]
    fn advance_pc(&mut self, pc: u64) {
        self.machine.cpu[0].pc = pc.wrapping_add(4);
    }

    /// Chunked guest load (8-byte chunks, each translated separately so a
    /// transfer crossing a page boundary still works). `Some(Ok(()))` on
    /// success, `Some(Err)` on a translation fault (no pc advance),
    /// `None` when the address is MMIO/device (caller falls through).
    fn fp_mem_load(&mut self, va: u64, buf: &mut [u8]) -> Option<Result<(), HaltReason>> {
        let mut off = 0usize;
        while off < buf.len() {
            let chunk = core::cmp::min(8, buf.len() - off);
            let cva = va.wrapping_add(off as u64);
            let pa = match self.translate_data_orch(cva, Access::Read) {
                Ok(p) => p,
                Err(r) => return Some(Err(r)),
            };
            let ro = match self.ram_offset(pa, chunk as u64) {
                Ok(o) => o,
                Err(_) => return None,
            };
            buf[off..off + chunk].copy_from_slice(&self.machine.ram[ro..ro + chunk]);
            off += chunk;
        }
        Some(Ok(()))
    }

    /// Chunked guest store. Same contract as `fp_mem_load`.
    fn fp_mem_store(&mut self, va: u64, data: &[u8]) -> Option<Result<(), HaltReason>> {
        if is_kernel_text_va(va) {
            self.invalidate_code_cache();
        }
        let mut off = 0usize;
        while off < data.len() {
            let chunk = core::cmp::min(8, data.len() - off);
            let cva = va.wrapping_add(off as u64);
            let pa = match self.translate_data_orch(cva, Access::Write) {
                Ok(p) => p,
                Err(r) => return Some(Err(r)),
            };
            let ro = match self.ram_offset(pa, chunk as u64) {
                Ok(o) => o,
                Err(_) => return None,
            };
            self.machine.ram[ro..ro + chunk].copy_from_slice(&data[off..off + chunk]);
            off += chunk;
        }
        Some(Ok(()))
    }

    fn fp_load_u64(&mut self, va: u64) -> Option<Result<u64, HaltReason>> {
        let mut b = [0u8; 8];
        match self.fp_mem_load(va, &mut b) {
            Some(Ok(())) => Some(Ok(u64::from_le_bytes(b))),
            Some(Err(r)) => Some(Err(r)),
            None => None,
        }
    }

    fn fp_store_u64(&mut self, va: u64, v: u64) -> Option<Result<(), HaltReason>> {
        self.fp_mem_store(va, &v.to_le_bytes())
    }
}

/// Extract lane `i` of width `esize` bits from a 128-bit vector value.
#[inline]
fn lane(v: u128, esize: u32, i: usize) -> u64 {
    ((v >> (i * esize as usize)) & ((1u128 << esize) - 1)) as u64
}

/// Set lane `i` of width `esize` bits in a 128-bit vector value.
#[inline]
fn set_lane(v: u128, esize: u32, i: usize, x: u64) -> u128 {
    let m: u128 = ((1u128 << esize) - 1) << (i * esize as usize);
    (v & !m) | (((x as u128) & ((1u128 << esize) - 1)) << (i * esize as usize))
}

/// Element size in bits from the 2-bit `size` field (00=8, 01=16, 10=32,
/// 11=64).
#[inline]
fn esize_of(size: u32) -> u32 {
    8 << size
}

/// AdvSIMD modified-immediate 64-bit expansion (MOVI .2d / MOVI d):
/// each bit of the 8-bit immediate expands to a full byte, MSB first.
#[inline]
fn movi_expand_64(imm8: u32) -> u64 {
    let mut v: u64 = 0;
    for i in 0..8 {
        if (imm8 >> (7 - i)) & 1 == 1 {
            v |= 0xFFu64 << (56 - i * 8);
        }
    }
    v
}

/// FP immediate expansion (ARM ARM FPExpandImm): imm8 = abcdefgh.
/// value = (-1)^a * 2^(u-3) * (16+efgh)/16, u = UInt(NOT(b):c:d).
/// f32: exp field = 124+u, frac = efgh<<19. f64: exp = 1020+u,
/// frac = efgh<<48. Verified against 16 assembler pairs (fmov #1.0,
/// #0.5, #2.0, #0.25, #4.0, #1.5, #0.75, #3.0, #-1.0, #0.125, #8.0,
/// #1.25, #1.75, #0.875, #16.0, d #-2.5).
#[inline]
fn fp_expand_imm(imm8: u32, is_double: bool) -> u64 {
    let a = (imm8 >> 7) & 1;
    let b = (imm8 >> 6) & 1;
    let c = (imm8 >> 5) & 1;
    let d = (imm8 >> 4) & 1;
    let efgh = imm8 & 0xF;
    let u = ((!b & 1) << 2) | (c << 1) | d;
    if is_double {
        let exp: u64 = 1020 + u as u64;
        ((a as u64) << 63) | (exp << 52) | ((efgh as u64) << 48)
    } else {
        let exp: u32 = 124 + u;
        (((a as u32) << 31) | (exp << 23) | ((efgh as u32) << 19)) as u64
    }
}

/// FP16 immediate expansion (ARM ARM VFPExpandImm, half precision):
/// same u = UInt(NOT(b):c:d) as f32/f64; exp field = 12+u,
/// frac = efgh<<6. Verified against 8 assembler pairs (fmov v.4h
/// #1.0, #0.5, #2.0, #4.0, #-1.0, #0.25, #1.5, #-2.5).
#[inline]
fn fp_expand_imm16(imm8: u32) -> u16 {
    let a = (imm8 >> 7) & 1;
    let b = (imm8 >> 6) & 1;
    let c = (imm8 >> 5) & 1;
    let d = (imm8 >> 4) & 1;
    let efgh = imm8 & 0xF;
    let u = ((!b & 1) << 2) | (c << 1) | d;
    let exp: u16 = (12 + u) as u16;
    ((a as u16) << 15) | (exp << 10) | ((efgh as u16) << 6)
}

/// Operation selected by the AdvSIMD modified-immediate decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModImmOp {
    /// MOVI: write the expanded immediate.
    Movi,
    /// MVNI: write the bitwise NOT of the expanded immediate.
    Mvni,
    /// ORR (immediate): Rd |= expanded immediate.
    Orr,
    /// BIC (immediate): Rd &= !expanded immediate.
    Bic,
    /// FMOV (vector, immediate), f32 lanes.
    Fmov32,
    /// FMOV (vector, immediate), f64 lanes.
    Fmov64,
    /// FMOV (vector, immediate), f16 lanes.
    Fmov16,
}

/// AdvSIMD modified-immediate expansion (ARM ARM AdvSIMDExpandImm), the
/// ONE shared decoder for the whole family (T782 Step 1c, expert #38):
/// MOVI / MVNI / ORR / BIC / FMOV (vector, immediate). Inputs are the raw
/// fields: op = bit 29, cmode = bits 15:12, imm8, Q, and bit 11 (the
/// FMOV-H selector). Returns (op, expanded 128-bit value) or None for
/// unallocated forms. The integer expansion (MOVI/MVNI/ORR/BIC) replicates
/// one lane (element size + shift/MSL from cmode) across the vector; the
/// FP expansion (FMOV) replicates one FP immediate. The caller writes the
/// value (MOVI/MVNI/FMOV), ORs it in (ORR), or ANDs its NOT in (BIC),
/// using set_q128 (Q=1) or set_q64 (Q=0, upper zeroed).
/// Unallocated and declined here (loud halt, never mis-executed):
/// FMOV .1d (Q=0, op=1, bit11=0) does not exist (assembler rejects it);
/// FMOV-H with op=1 (bit11=1) is undefined (objdump: .inst undefined).
/// All words are assembler-verified (probes 1c/1c3/1c4/1c5).
fn advsimd_expand_imm(
    op: u32,
    cmode: u32,
    imm8: u32,
    q: bool,
    bit11: u32,
) -> Option<(ModImmOp, u128)> {
    if bit11 == 1 && cmode != 0xF {
        return None; // bit11=1 only selects FMOV-H; otherwise unallocated.
    }
    if cmode == 0xF {
        if bit11 == 1 {
            // FMOV .4h/.8h (f16). op=1 with bit11=1 is undefined.
            if op != 0 {
                return None;
            }
            let h = fp_expand_imm16(imm8) as u128;
            let n = if q { 8 } else { 4 };
            let mut v: u128 = 0;
            for _ in 0..n {
                v = (v << 16) | h;
            }
            return Some((ModImmOp::Fmov16, v));
        }
        // FMOV .2s/.4s (f32, op=0) or .2d (f64, op=1, Q=1 only).
        if op == 0 {
            let w = fp_expand_imm(imm8, false) as u32 as u128;
            let n = if q { 4 } else { 2 };
            let mut v: u128 = 0;
            for _ in 0..n {
                v = (v << 32) | w;
            }
            return Some((ModImmOp::Fmov32, v));
        }
        if !q {
            return None; // FMOV .1d does not exist.
        }
        let d = fp_expand_imm(imm8, true) as u128;
        return Some((ModImmOp::Fmov64, d | (d << 64)));
    }
    if cmode == 0xE {
        // .16b/.8b (op=0) or .2d/.1d (op=1, bit-expanded 64-bit).
        if op == 0 {
            let b = imm8 as u128;
            let n = if q { 16 } else { 8 };
            let mut v: u128 = 0;
            for _ in 0..n {
                v = (v << 8) | b;
            }
            return Some((ModImmOp::Movi, v));
        }
        let e = movi_expand_64(imm8) as u128;
        return Some((ModImmOp::Movi, if q { e | (e << 64) } else { e }));
    }
    // Integer lane: (element size, shift, MSL?) from cmode; op + cmode
    // parity select the operation (0xC/0xD are always MOVI/MVNI).
    let (esz, shift, msl): (u32, u32, bool) = match cmode {
        0x0 | 0x1 => (32, 0, false),
        0x2 | 0x3 => (32, 8, false),
        0x4 | 0x5 => (32, 16, false),
        0x6 | 0x7 => (32, 24, false),
        0x8 | 0x9 => (16, 0, false),
        0xA | 0xB => (16, 8, false),
        0xC => (32, 8, true),
        0xD => (32, 16, true),
        _ => return None,
    };
    let mop = match cmode {
        0xC | 0xD => {
            if op == 0 {
                ModImmOp::Movi
            } else {
                ModImmOp::Mvni
            }
        }
        _ => match (op, cmode & 1) {
            (0, 0) => ModImmOp::Movi,
            (1, 0) => ModImmOp::Mvni,
            (0, 1) => ModImmOp::Orr,
            (1, 1) => ModImmOp::Bic,
            _ => return None,
        },
    };
    let mask: u128 = if esz == 32 { 0xFFFF_FFFF } else { 0xFFFF };
    let msl_mask: u128 = if msl { (1u128 << shift) - 1 } else { 0 };
    let lane = (((imm8 as u128) << shift) | msl_mask) & mask;
    let nlanes = if q { 128 / esz as usize } else { 64 / esz as usize };
    let mut v: u128 = 0;
    for _ in 0..nlanes {
        v = (v << esz) | lane;
    }
    if mop == ModImmOp::Mvni {
        let top: u128 = if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFF };
        v = (!v) & top;
    }
    Some((mop, v))
}

/// Set NZCV in pstate from an f32/f64 comparison: EQ (Z=1,C=1),
/// LT (N=1), GT (C=1), unordered/NaN (C=1,V=1).
fn fcmp_nzcv_lt_eq_gt_unordered(order: Option<core::cmp::Ordering>) -> u64 {
    match order {
        Some(core::cmp::Ordering::Equal) => FLAG_Z | FLAG_C,
        Some(core::cmp::Ordering::Less) => FLAG_N,
        Some(core::cmp::Ordering::Greater) => FLAG_C,
        None => FLAG_C | FLAG_V,
    }
}

// ---------------------------------------------------------------------------
// Dispatch: ONE call site at the bottom of `execute_arm64` (before §24).
// Returns Some(...) when claimed, None when the word belongs to §24 / U1.
// ---------------------------------------------------------------------------

impl Orchestrator {
    pub fn fp_simd_exec(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        // AdvSIMD modified immediate first: the whole MOVI/MVNI/ORR/BIC/
        // FMOV family via the shared helper; it overlaps the old §24c
        // mask (removed as subsumed) and the shift-imm class (immh==0
        // discriminates: shift-imm declines here, mod-imm declines there).
        if let Some(r) = self.fp_mod_imm(word, pc) {
            return Some(r);
        }
        // Scalar FP data-processing.
        if (word & 0x7F80_0000) == 0x1E00_0000 {
            if let Some(r) = self.fp_scalar(word, pc) {
                return Some(r);
            }
        }
        // AdvSIMD three-register-same / one-source class.
        if (word & 0x8000_0000) == 0 && (word >> 24) & 0x1F == 0x0E {
            if let Some(r) = self.fp_simd_3reg(word, pc) {
                return Some(r);
            }
        }
        // AdvSIMD shift-by-immediate class.
        if (word & 0x8000_0000) == 0 && (word >> 24) & 0x1F == 0x0F {
            if let Some(r) = self.fp_shift_imm(word, pc) {
                return Some(r);
            }
        }
        // LD1 / LD4 multiple-structure (T782 EL1: widened mask; bit22
        // is L, so loads go to fp_ld_multi and stores to fp_st_multi).
        if (word & 0xBF20_0000) == 0x0C00_0000 {
            if (word >> 22) & 1 == 1 {
                if let Some(r) = self.fp_ld_multi(word, pc) {
                    return Some(r);
                }
            } else if let Some(r) = self.fp_st_multi(word, pc) {
                return Some(r);
            }
        }
        // LD1R / LD1 single-structure (T782 Step 1c build #3; bit22
        // is L, so loads go to fp_ld1r / fp_ld1_single; ST1R/ST1
        // decline inside those functions and fall through).
        if (word & 0xBF20_0000) == 0x0D00_0000 {
            if (word >> 22) & 1 == 1 {
                if let Some(r) = self.fp_ld1r(word, pc) {
                    return Some(r);
                }
                if let Some(r) = self.fp_ld1_single(word, pc) {
                    return Some(r);
                }
            }
        }
        // AdvSIMD scalar copy (DUP scalar element, class 0x1E).
        if (word & 0x8000_0000) == 0 && (word >> 24) & 0x1F == 0x1E {
            if let Some(r) = self.fp_scalar_dup(word, pc) {
                return Some(r);
            }
            // UCVTF (scalar) and ADDP (scalar) share this class
            // (T782 Step 1c build #3); fp_scalar_dup declines them.
            if let Some(r) = self.fp_scalar_cvt(word, pc) {
                return Some(r);
            }
            if let Some(r) = self.fp_addp_scalar(word, pc) {
                return Some(r);
            }
        }
        // LDP / STP D pairs.
        if (word & 0xFF00_0000) == 0x6C00_0000 || (word & 0xFF00_0000) == 0x6D00_0000 {
            if let Some(r) = self.fp_ldp_stp_d(word, pc) {
                return Some(r);
            }
        }
        // T782 Step 1b: LDR/STR single B/H, unsigned immediate.
        if (word >> 24) & 0x3F == 0x3D {
            if let Some(r) = self.fp_ldst_single_bh(word, pc) {
                return Some(r);
            }
        }
        // T782 Step 1b: LDP/STP Q pairs with SP base (U2 traps these).
        if (word >> 25) & 0x1F == 0b10110 {
            if let Some(r) = self.fp_ldp_stp_q_sp(word, pc) {
                return Some(r);
            }
        }
        // Unscaled LD/ST collision forms (pre/post-index, reg-offset).
        if (word >> 24) & 0x3F == 0x3C {
            if let Some(r) = self.fp_ldst_unscaled(word, pc) {
                return Some(r);
            }
        }
        None
    }

    // ------------------------------------------------------------------
    // AdvSIMD modified immediate (T782 Step 1c, expert #38): the WHOLE
    // family (MOVI/MVNI/ORR/BIC/FMOV vector-immediate) via the one shared
    // AdvSIMDExpandImm helper. Replaces the old MOVI-only arms
    // (fp_movi_ext); §24c's MOVI arm in lib.rs is removed as subsumed.
    // Fail-closed: unallocated (op, cmode, Q, bit11) forms return None
    // and halt loud via U1, never mis-executed.
    // ------------------------------------------------------------------
    fn fp_mod_imm(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        // Full fixed-field check: bit31=0, bits[28:24]=01111 (the class),
        // bit 23 = 0 and bits[22:19] = 0 (immh == 0: the MOVI/shift-imm
        // discriminator; shift-imm has immh != 0 there), bit 10 = 1.
        // Bit 11 is NOT pinned here: 0 for MOVI/MVNI/ORR/BIC/FMOV-S/D,
        // 1 for FMOV-H; the helper rejects bit11=1 for cmode != 0xF.
        if (word & 0x8000_0000) != 0 || (word >> 24) & 0x1F != 0x0F {
            return None;
        }
        if (word >> 19) & 0x1F != 0 {
            return None;
        }
        if (word >> 10) & 1 != 1 {
            return None;
        }
        let q = (word >> 30) & 1 == 1;
        let op = (word >> 29) & 1;
        let cmode = (word >> 12) & 0xF;
        let imm8 = (((word >> 16) & 0x7) << 5) | ((word >> 5) & 0x1F);
        let bit11 = (word >> 11) & 1;
        let rd = (word & 0x1F) as usize;
        let (mop, value) = advsimd_expand_imm(op, cmode, imm8, q, bit11)?;
        match mop {
            ModImmOp::Movi | ModImmOp::Mvni | ModImmOp::Fmov32 | ModImmOp::Fmov64
            | ModImmOp::Fmov16 => {
                if q {
                    self.set_q128(rd, value);
                } else {
                    self.set_q64(rd, value as u64);
                }
            }
            ModImmOp::Orr => {
                let dmask: u128 = if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFF };
                let res = (self.q128(rd) & dmask) | value;
                if q {
                    self.set_q128(rd, res);
                } else {
                    self.set_q64(rd, res as u64);
                }
            }
            ModImmOp::Bic => {
                let dmask: u128 = if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFF };
                let res = (self.q128(rd) & dmask) & !value;
                if q {
                    self.set_q128(rd, res);
                } else {
                    self.set_q64(rd, res as u64);
                }
            }
        }
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // ------------------------------------------------------------------
    // Scalar FP (§7): FMOV (5 forms) first, then FADD/FSUB/FMUL/FDIV/
    // FCMP/SCVTF/UCVTF/FCVT/FCVTZS/FCVTZU/FCSEL/FABS/FNEG/FMOV-imm.
    // Real f32/f64 semantics, RN rounding, NaN/Inf propagation, NZCV.
    // ------------------------------------------------------------------
    fn fp_scalar(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        let sf = (word >> 31) & 1 == 1;
        let typ = (word >> 21) & 0x3; // 1=S, 3=D (H=0 unsupported)
        let rmode = (word >> 19) & 0x3;
        let op3 = (word >> 16) & 0x7;
        let sub6 = (word >> 10) & 0x3F;
        let b11_10 = (word >> 10) & 0x3;
        let rn = ((word >> 5) & 0x1F) as usize;
        let rm = ((word >> 16) & 0x1F) as usize;
        let rd = (word & 0x1F) as usize;
        let is_d = match typ {
            1 => false,
            3 => true,
            _ => return None,
        };

        // FMOV (immediate) FIRST: bits[12:10]==100, bits[9:5]==0, imm8 =
        // bits[20:13]. The rmode/op3 fields overlap the immediate here,
        // so this must precede every rmode-based decode. Verified on
        // fmov s30,#1.0 (0x1e2e101e) and fmov d0,#2.5 (0x1e609000).
        // FRINT/FSQRT/FMAX/FMIN words were assembled and do not match
        // this pattern (their bits[12:10] != 100), so it is unambiguous
        // inside the FP guard.
        if (word >> 10) & 0x7 == 0b100 && rn == 0 {
            let imm8 = (word >> 13) & 0xFF;
            let bits = fp_expand_imm(imm8, is_d);
            self.set_q64(rd, bits);
            self.advance_pc(pc);
            return Some(Ok(()));
        }
        // FP arithmetic (2-source): b11_10==2, opcode in bits[15:12].
        // Bits[20:16] are Rm here, so rmode/op3 are meaningless for
        // this class — the check must precede the rmode dispatch
        // (an Rm >= 8 would otherwise look like rmode 1 or 3).
        // FMAX (opc 4) and FNMUL (opc 8) are DEFERRED to Build 3b
        // (cold strtod tail); they decline here and halt loud.
        if b11_10 == 2 {
            let opc = (word >> 12) & 0xF;
            let a_lo = self.machine.cpu[0].qregs[rn][0];
            let b_lo = self.machine.cpu[0].qregs[rm][0];
            if is_d {
                let a = f64::from_bits(a_lo);
                let b = f64::from_bits(b_lo);
                let r = match opc {
                    0 => a * b,
                    1 => a / b,
                    2 => a + b,
                    3 => a - b,
                    _ => return None,
                };
                self.set_q64(rd, r.to_bits());
            } else {
                let a = f32::from_bits(a_lo as u32);
                let b = f32::from_bits(b_lo as u32);
                let r = match opc {
                    0 => a * b,
                    1 => a / b,
                    2 => a + b,
                    3 => a - b,
                    _ => return None,
                };
                self.set_q64(rd, r.to_bits() as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }
        // FCSEL: b11_10==3, cond in bits[15:12]. Bits[20:16] are Rm.
        if b11_10 == 3 {
            let cond = ((word >> 12) & 0xF) as u8;
            let pstate = self.machine.cpu[0].pstate;
            let pick = if condition_holds(cond, pstate) { rn } else { rm };
            let v = self.machine.cpu[0].qregs[pick][0];
            if is_d {
                self.set_q64(rd, v);
            } else {
                self.set_q64(rd, v as u32 as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }
        // FCMP / FCMPE: sub6==0x08, b11_10==0. Bits[20:16] are Rm, so
        // this must precede the rmode dispatch. Bit3 selects the
        // immediate form (#0.0); bit4 selects FCMPE (signalling NaN) —
        // the engine models no FP exceptions, so both behave the same.
        if sub6 == 0x08 && b11_10 == 0 {
            let is_imm = (word >> 3) & 1 == 1;
            let a_lo = self.machine.cpu[0].qregs[rn][0];
            let nzcv = if is_d {
                let a = f64::from_bits(a_lo);
                let b = if is_imm {
                    0.0
                } else {
                    f64::from_bits(self.machine.cpu[0].qregs[rm][0])
                };
                fcmp_nzcv_lt_eq_gt_unordered(a.partial_cmp(&b))
            } else {
                let a = f32::from_bits(a_lo as u32);
                let b = if is_imm {
                    0.0
                } else {
                    f32::from_bits(self.machine.cpu[0].qregs[rm][0] as u32)
                };
                fcmp_nzcv_lt_eq_gt_unordered(a.partial_cmp(&b))
            };
            let p = &mut self.machine.cpu[0].pstate;
            *p = (*p & !FLAGS_NZCV_MASK) | nzcv;
            self.advance_pc(pc);
            return Some(Ok(()));
        }
        // FCVTZS / FCVTZU: rmode==3, op3==0/1, sub6==0x00.
        if rmode == 3 {
            let is_unsigned = match op3 {
                0 => false,
                1 => true,
                _ => return None,
            };
            if sub6 != 0x00 {
                return None;
            }
            let (fbits, is_f64) = if is_d {
                (self.machine.cpu[0].qregs[rn][0], true)
            } else {
                (self.machine.cpu[0].qregs[rn][0] as u32 as u64, false)
            };
            // The conversion saturates at the DESTINATION width (sf:
            // W=32, X=64); Rust `as` saturates and maps NaN to 0, matching
            // ARM. write_gp zero-extends a W result.
            let val: u64 = match (is_unsigned, is_f64, sf) {
                (false, true, true) => f64::from_bits(fbits) as i64 as u64,
                (false, true, false) => f64::from_bits(fbits) as i32 as i64 as u64,
                (false, false, true) => f32::from_bits(fbits as u32) as i64 as u64,
                (false, false, false) => f32::from_bits(fbits as u32) as i32 as i64 as u64,
                (true, true, true) => f64::from_bits(fbits) as u64,
                (true, true, false) => f64::from_bits(fbits) as u32 as u64,
                (true, false, true) => f32::from_bits(fbits as u32) as u64,
                (true, false, false) => f32::from_bits(fbits as u32) as u32 as u64,
            };
            self.write_gp(rd, val, sf);
            self.advance_pc(pc);
            return Some(Ok(()));
        }
        // FCVTPS / FCVTPU / FCVTMS / FCVTMU (T782 Step 1c build #2,
        // Lane 5): rmode==1 (toward +inf) / rmode==2 (toward -inf),
        // op3==0/1, sub6==0x00 — the same shape as FCVTZS/ZU (rmode==3).
        // FRINT* have op3 4-7 and sub6 0x10/0x30, so they do not match
        // this arm (and measured rmode==0, not 1/2 — FRINTM/FRINTP
        // are deferred to Build 3b; an earlier comment claiming they
        // share rmode 1/2 was wrong). Rust / +  saturates and
        // maps NaN to 0, matching ARM, the same way the rmode==3 arm
        // already does. Sweep word 0x9e29000a (fcvtpu x10, s0, linker64
        // libcxx hash-table routine at 0x6be2c, 52 static instances).
        if rmode == 1 || rmode == 2 {
            let is_unsigned = match op3 {
                0 => false,
                1 => true,
                _ => return None,
            };
            if sub6 != 0x00 {
                return None;
            }
            let (fbits, is_f64) = if is_d {
                (self.machine.cpu[0].qregs[rn][0], true)
            } else {
                (self.machine.cpu[0].qregs[rn][0] as u32 as u64, false)
            };
            // Round first, then saturate at the DESTINATION width (sf).
            let val: u64 = if is_f64 {
                let f = f64::from_bits(fbits);
                let r = if rmode == 1 { f.ceil() } else { f.floor() };
                match (is_unsigned, sf) {
                    (false, true) => r as i64 as u64,
                    (false, false) => r as i32 as i64 as u64,
                    (true, true) => r as u64,
                    (true, false) => r as u32 as u64,
                }
            } else {
                let f = f32::from_bits(fbits as u32);
                let r = if rmode == 1 { f.ceil() } else { f.floor() };
                match (is_unsigned, sf) {
                    (false, true) => r as i64 as u64,
                    (false, false) => r as i32 as i64 as u64,
                    (true, true) => r as u64,
                    (true, false) => r as u32 as u64,
                }
            };
            self.write_gp(rd, val, sf);
            self.advance_pc(pc);
            return Some(Ok(()));
        }
        if rmode != 0 {
            return None;
        }

        // SCVTF / UCVTF: op3==2/3, b11_10==0, sub6==0x00.
        if b11_10 == 0 && sub6 == 0x00 && (op3 == 2 || op3 == 3) {
            let src = self.read_gp(rn, sf);
            let bits: u64 = if op3 == 2 {
                // SCVTF (signed).
                if is_d {
                    if sf {
                        (src as i64 as f64).to_bits()
                    } else {
                        (src as i32 as f64).to_bits()
                    }
                } else if sf {
                    (src as i64 as f32).to_bits() as u64
                } else {
                    (src as i32 as f32).to_bits() as u64
                }
            } else if is_d {
                // UCVTF (unsigned).
                if sf {
                    (src as f64).to_bits()
                } else {
                    (src as u32 as f64).to_bits()
                }
            } else if sf {
                (src as f32).to_bits() as u64
            } else {
                (src as u32 as f32).to_bits() as u64
            };
            self.set_q64(rd, bits);
            self.advance_pc(pc);
            return Some(Ok(()));
        }
        // FCVT: op3==2, b11_10==0; sub6==0x30 (d<-s, typ==S) or
        // sub6==0x10 (s<-d, typ==D). Half-precision is out of scope.
        if op3 == 2 && b11_10 == 0 && (sub6 == 0x30 || sub6 == 0x10) {
            if sub6 == 0x30 && !is_d {
                let s = f32::from_bits(self.machine.cpu[0].qregs[rn][0] as u32);
                self.set_q64(rd, (s as f64).to_bits());
            } else if sub6 == 0x10 && is_d {
                let d = f64::from_bits(self.machine.cpu[0].qregs[rn][0]);
                self.set_q64(rd, (d as f32).to_bits() as u64);
            } else {
                return None;
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }
        // FMOV general: op3==6 (FP->GP), op3==7 (GP->FP). b11_10==0,
        // sub6==0x00. sf must match the FP width (s<->w, d<->x).
        if b11_10 == 0 && sub6 == 0x00 && (op3 == 6 || op3 == 7) {
            if sf != is_d {
                return None;
            }
            if op3 == 6 {
                // FP -> GP.
                let v = self.machine.cpu[0].qregs[rn][0];
                self.write_gp(rd, if is_d { v } else { v as u32 as u64 }, is_d);
            } else {
                // GP -> FP.
                let v = self.read_gp(rn, is_d);
                self.set_q64(rd, v);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }
        if op3 == 0 && b11_10 == 0 && sub6 == 0x10 {
            // FMOV (register): FP -> FP. sf==0 for both S and D forms.
            if sf {
                return None;
            }
            let v = self.machine.cpu[0].qregs[rn][0];
            if is_d {
                self.set_q64(rd, v);
            } else {
                self.set_q64(rd, v as u32 as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }
        // FABS: op3==0, sub6==0x30. FNEG: op3==1, sub6==0x10.
        if b11_10 == 0 && ((op3 == 0 && sub6 == 0x30) || (op3 == 1 && sub6 == 0x10)) {
            let v = self.machine.cpu[0].qregs[rn][0];
            let r = if is_d {
                if op3 == 0 {
                    v & 0x7FFF_FFFF_FFFF_FFFF
                } else {
                    v ^ 0x8000_0000_0000_0000
                }
            } else if op3 == 0 {
                (v as u32 & 0x7FFF_FFFF) as u64
            } else {
                (v as u32 ^ 0x8000_0000) as u64
            };
            self.set_q64(rd, r);
            self.advance_pc(pc);
            return Some(Ok(()));
        }
        None
    }
}

// ---------------------------------------------------------------------------
// AdvSIMD integer batch (§4b/§4c/§6). Families are keyed by
// (U, bit21, opc5, bit10); every combination below is unique, so no two
// families collide. Data sizes: Q=128, else 64. A write to a 64-bit (Q=0)
// destination zeroes bits[127:64] (ARM ARM V{datasize} rule); the same
// applies to scalar FP (S: bits[127:32]=0) via set_q64.
// ---------------------------------------------------------------------------

impl Orchestrator {
    // DUP/INS imm5 one-hot decode: the lowest set bit of imm5 selects
    // the element size (bit0->8, bit1->16, bit2->32, bit3->64) and the
    // bits above it are the element index. Returns None for imm5==0 and
    // for values that are not a one-hot size encoding (e.g. imm5==0b10000,
    // the DUP/INS-general form, which this module declines).
    #[inline]
    fn imm5_esz_idx(imm5: u32) -> Option<(u32, usize)> {
        if imm5 & 0x1 == 1 {
            Some((8, (imm5 >> 1) as usize))
        } else if imm5 & 0x3 == 0x2 {
            Some((16, (imm5 >> 2) as usize))
        } else if imm5 & 0x7 == 0x4 {
            Some((32, (imm5 >> 3) as usize))
        } else if imm5 & 0xF == 0x8 {
            Some((64, (imm5 >> 4) as usize))
        } else {
            None
        }
    }

    fn fp_simd_3reg(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        let q = (word >> 30) & 1 == 1;
        let u = (word >> 29) & 1;
        let size = (word >> 22) & 0x3;
        let b21 = (word >> 21) & 1;
        let rm = ((word >> 16) & 0x1F) as usize;
        let opc5 = (word >> 11) & 0x1F;
        let b10 = (word >> 10) & 1;
        let rn = ((word >> 5) & 0x1F) as usize;
        let rd = (word & 0x1F) as usize;
        let datasize: usize = if q { 128 } else { 64 };
        let dmask: u128 = if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFF };

        // EXT: U=1, bit21=0, bit15=0, bit10=0, size==0; imm4 is
        // bits[14:11] (opc5's low 4 bits — opc5 itself varies with
        // imm4, so an opc5==0x00 check only matches imm4==0).
        if u == 1 && b21 == 0 && (word & 0x8000) == 0 && b10 == 0 && size == 0 {
            let imm4 = (word >> 11) & 0xF;
            let pos = (imm4 * 8) as usize;
            if pos >= datasize {
                return None;
            }
            let vn = self.q128(rn);
            let vm = self.q128(rm);
            let res: u128 = if q {
                if pos == 0 {
                    vn
                } else {
                    (vn >> pos) | (vm << (128 - pos))
                }
            } else {
                let a = vn & 0xFFFF_FFFF_FFFF_FFFF;
                let b = vm & 0xFFFF_FFFF_FFFF_FFFF;
                if pos == 0 {
                    a
                } else {
                    (a >> pos) | (b << (64 - pos))
                }
            };
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // DUP (element): U=0, bit21=0, opc5=0x00, bit10=1.
        if u == 0 && b21 == 0 && opc5 == 0x00 && b10 == 1 {
            let imm5 = (word >> 16) & 0x1F;
            // One-hot in the low bits: bit0->8-bit, bit1->16, bit2->32,
            // bit3->64. Anything else (incl. imm5==0) is not DUP-element.
            let (esz, idx) = match Self::imm5_esz_idx(imm5) {
                Some(v) => v,
                None => return None,
            };
            let val = lane(self.q128(rn), esz, idx);
            let nlanes = datasize / esz as usize;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                res = set_lane(res, esz, i, val);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // UMOV (T782 Step 1c build #2): U=0, bit21=0, opc5=0x07,
        // bit10=1. Copies one lane of Vn to a GP register,
        // zero-extended. Xd form (Q=1) takes D lanes only; Wd form
        // (Q=0) takes B/H/S lanes. Sweep word 0x4e083c01 (mov x1,
        // v0.d[0], __dl___strrchr_aarch64). ZIP1 shares opc5==0x07
        // but has bit10==0, so it does not collide.
        if u == 0 && b21 == 0 && opc5 == 0x07 && b10 == 1 {
            let imm5 = (word >> 16) & 0x1F;
            let (esz, idx) = match Self::imm5_esz_idx(imm5) {
                Some(v) => v,
                None => return None,
            };
            if (q && esz != 64) || (!q && esz == 64) {
                return None;
            }
            let val = lane(self.q128(rn), esz, idx);
            self.write_gp(rd, val, q);
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // SMOV (T782 Step 1c build #2): U=0, bit21=0, opc5=0x05,
        // bit10=1. Sign-extended lane to a GP register. Xd takes
        // B/H/S lanes; Wd takes B/H lanes (a 32-bit lane to Wd is
        // just UMOV, so the assembler rejects it). Bit21 is 0 for
        // SMOV (same as UMOV); opc5 separates the two.
        if u == 0 && b21 == 0 && opc5 == 0x05 && b10 == 1 {
            let imm5 = (word >> 16) & 0x1F;
            let (esz, idx) = match Self::imm5_esz_idx(imm5) {
                Some(v) => v,
                None => return None,
            };
            if esz == 64 || (!q && esz == 32) {
                return None;
            }
            let raw = lane(self.q128(rn), esz, idx);
            let val: u64 = match (esz, q) {
                (8, true) => (raw as u8 as i8) as i64 as u64,
                (8, false) => (raw as u8 as i8) as i32 as i64 as u64,
                (16, true) => (raw as u16 as i16) as i64 as u64,
                (16, false) => (raw as u16 as i16) as i32 as i64 as u64,
                (32, true) => (raw as u32 as i32) as i64 as u64,
                _ => return None,
            };
            self.write_gp(rd, val, q);
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // ADD (vector): U=0, bit21=1, opc5=0x10, bit10=1. Per-lane
        // wrapping add, no flags. (SUB is U=1 and stays unclaimed.)
        if u == 0 && b21 == 1 && opc5 == 0x10 && b10 == 1 {
            let esz = match size {
                0 => 8u32,
                1 => 16,
                2 => 32,
                3 => 64,
                _ => return None,
            };
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let av = lane(a, esz, i);
                let bv = lane(b, esz, i);
                res = set_lane(res, esz, i, av.wrapping_add(bv) & lmask);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // USHL (T782 Step 1c build #2c; Build 3 item #0 fixes the shift
        // count, expert #43): U=1, bit21=1, opc5=0x08, bit10=1.
        // Unsigned shift-left by register: per lane, the signed shift
        // count comes from the Vm lane; a non-negative count shifts
        // left, a negative count shifts right (logical), and a magnitude
        // >= esize yields zero. General over esize like ADD; Q selects
        // 64/128-bit datasize. SSHL (U=0) stays unclaimed. Guard mask
        // (word & 0xBF20FC00) == 0x2E204400 (collision-checked: all 8
        // tail words MATCH, the SSHL twin 0x0eba44e7 excluded). Live
        // wall: 0x2eba44e7 (ushl v7.2s, v7.2s, v26.2s) at 0x401150 in
        // the sha256_file hex-encode tail (5B slim boot, build #2b
        // runner). Build 3 fix (expert #43 USHL bug, both parts):
        // (1) the shift count is SInt(Elem[Vm, e, esize]<7:0>) — the
        // BOTTOM BYTE only, sign-extended, for every esize; the 2c code
        // sign-extended the FULL lane per esize, so esize 32 with Vm
        // lane 0x000000FC gave +252 (result 0) instead of -4 (shift
        // right by 4). (2) size==3 && !q (the .1d form) is UNDEFINED
        // per the ARM ARM — GNU as rejects `ushl v0.1d, ...` and
        // objdump prints the word 0x2ee24420 as `.inst ...; undefined`
        // — so it declines here (loud IllegalInstruction halt) instead
        // of executing as a 1-lane 64-bit op.
        if u == 1 && b21 == 1 && opc5 == 0x08 && b10 == 1 {
            if size == 3 && !q {
                return None;
            }
            let esz = match size {
                0 => 8u32,
                1 => 16,
                2 => 32,
                3 => 64,
                _ => return None,
            };
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let av = lane(a, esz, i);
                let bv = lane(b, esz, i);
                // Signed shift count from the BOTTOM BYTE of the Vm
                // lane only (ARM ARM USHL: SInt(Elem[Vm]<7:0>)).
                let shift: i64 = (bv as u8 as i8) as i64;
                let out: u64 = if shift >= 0 {
                    let m = shift as u64;
                    if m >= esz as u64 {
                        0
                    } else {
                        (av << (m as u32)) & lmask
                    }
                } else {
                    let m = shift.unsigned_abs();
                    if m >= esz as u64 {
                        0
                    } else {
                        av >> (m as u32)
                    }
                };
                res = set_lane(res, esz, i, out);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // REV32: U=1, bit21=1, opc5=0x01, bit10=0, Rm==0. Reverses the
        // order of the elements within each 32-bit word: size 0 swaps
        // the 4 bytes, size 1 swaps the 2 halfwords, size 2 is the
        // identity (one 32-bit element per word), size 3 is unallocated.
        // The vectors pre-draft's .8h expectation is a REV16 result
        // (byte-swap within lanes); the ARM ARM order-swap is used here
        // (its .16b case corroborates the definition).
        if u == 1 && b21 == 1 && opc5 == 0x01 && b10 == 0 && rm == 0 {
            if size == 3 {
                return None;
            }
            let src = self.q128(rn) & dmask;
            let nwords = datasize / 32;
            let mut res: u128 = 0;
            for w in 0..nwords {
                let word32 = ((src >> (w * 32)) & 0xFFFF_FFFF) as u32;
                let rev = match size {
                    0 => word32.swap_bytes(),
                    1 => ((word32 & 0xFFFF) << 16) | (word32 >> 16),
                    _ => word32,
                };
                res |= (rev as u128) << (w * 32);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }
        // INS (element): U=1, bit21=0, bit10=1. Inserts one lane of
        // Vn into Vd. Dest index/size come from imm5 (one-hot, as DUP);
        // source index is bits[15:11], left-aligned: src =
        // S >> (4 - nbits) where nbits = log2(128/esz), and the low
        // bits of S must be zero (assembler-verified on 17 words,
        // incl. the b[12]/b[13] disambiguation pair). NOTE: bits[15:11]
        // are the SOURCE index here, not an opcode — an earlier draft
        // required opc5==0x00, which only matches S==0 (the d-form) and
        // wrongly declined every S!=0 form (caught by the b[12] test).
        // (U=1, bit21=0, bit10=1) is exclusive to INS in this function:
        // EXT needs bit10==0, every three-register-same arm needs
        // bit21==1, DUP/UZP/ZIP need U==0. INS (general) is U==0 with
        // imm5==0b10000 and declines via the one-hot check below.
        if u == 1 && b21 == 0 && b10 == 1 {
            let imm5 = (word >> 16) & 0x1F;
            let (esz, idx) = match Self::imm5_esz_idx(imm5) {
                Some(v) => v,
                None => return None,
            };
            let nbits: u32 = match esz {
                8 => 4,
                16 => 3,
                32 => 2,
                64 => 1,
                _ => return None,
            };
            let shift = 4 - nbits;
            let sfield = (word >> 11) & 0x1F;
            if sfield & ((1u32 << shift) - 1) != 0 {
                return None;
            }
            let sidx = (sfield >> shift) as usize;
            let val = lane(self.q128(rn), esz, sidx);
            let mut res = self.q128(rd) & dmask;
            res = set_lane(res, esz, idx, val);
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }
        // CNT: U=0, bit21=1, opc5=0x0B, bit10=0, bits[20:16]==0.
        if u == 0 && b21 == 1 && opc5 == 0x0B && b10 == 0 && rm == 0 {
            let esz = match size {
                0 => 8u32,
                1 => 16,
                2 => 32,
                _ => return None,
            };
            let nlanes = datasize / esz as usize;
            let src = self.q128(rn) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = lane(src, esz, i);
                let c = v.count_ones() as u64;
                res = set_lane(res, esz, i, c);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // ADDV: U=0, bit21=1, opc5=0x17, bit10=0, bits[20:16]==0b10001.
        if u == 0 && b21 == 1 && opc5 == 0x17 && b10 == 0 && rm == 0b10001 {
            let esz = match size {
                0 => 8u32,
                1 => 16,
                2 => 32,
                _ => return None,
            };
            let nlanes = datasize / esz as usize;
            let src = self.q128(rn) & dmask;
            let mut sum: u64 = 0;
            for i in 0..nlanes {
                sum = sum.wrapping_add(lane(src, esz, i));
            }
            // Sum wraps at the element width; bits[127:esz]=0.
            let mask = if esz == 64 {
                u64::MAX
            } else {
                (1u64 << esz) - 1
            };
            self.set_q128(rd, (sum & mask) as u128);
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // UADDLV / SADDLV (T782 Step 1c build #2): bit21=1,
        // opc5=0x07, bit10=0, bits[20:16]==0b10000. Widening
        // across-lanes add: H<-8b, S<-16b, D<-32b; the sums always fit
        // the doubled width, so no saturation is needed. Sweep word
        // 0x2e303800 (uaddlv h0, v0.8b, linker64 popcount idiom in
        // soinfo::prelink_image). FMAXV/FMINV share the class but use
        // opc5==0x1F; CMHS uses opc5==0x07 with bit10==1.
        if b21 == 1 && opc5 == 0x07 && b10 == 0 && rm == 0b10000 {
            let esz = match size {
                0 => 8u32,
                1 => 16,
                2 => 32,
                _ => return None,
            };
            let nlanes = datasize / esz as usize;
            let src = self.q128(rn) & dmask;
            let dmask2: u64 = if esz == 32 {
                u64::MAX
            } else {
                (1u64 << (2 * esz)) - 1
            };
            let val: u64 = if u == 1 {
                let mut sum: u64 = 0;
                for i in 0..nlanes {
                    sum = sum.wrapping_add(lane(src, esz, i));
                }
                sum & dmask2
            } else {
                let mut sum: i64 = 0;
                for i in 0..nlanes {
                    let v = lane(src, esz, i);
                    let sv: i64 = match esz {
                        8 => (v as u8 as i8) as i64,
                        16 => (v as u16 as i16) as i64,
                        _ => (v as u32 as i32) as i64,
                    };
                    sum = sum.wrapping_add(sv);
                }
                (sum as u64) & dmask2
            };
            self.set_q64(rd, val);
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // SHLL / SHLL2 (T782 Step 1c build #2): U=1, bit21=1,
        // opc5=0x07, bit10=0, bits[20:16]==0b00001. Widen then shift
        // left by the source element size (the shift is implicit:
        // class 0x0E carries no immediate field, GAS accepts only
        // #8/#16/#32). Q selects the source half; dest is always
        // the full 128-bit Vd. UADDLV shares opc5 but has
        // rm==0b10000; XTN has opc5==0x05; CMHS has bit10==1.
        // U=0 stays unclaimed.
        if ((word >> 31) & 1) == 0 && u == 1 && b21 == 1 && opc5 == 0x07 && b10 == 0 && rm == 0b00001 {
            let src_esz = match size {
                0 => 8u32,
                1 => 16,
                2 => 32,
                _ => return None,
            };
            let dst_esz = src_esz * 2;
            let shift = src_esz;
            let src = self.q128(rn);
            let half: u128 = if q { src >> 64 } else { src & 0xFFFF_FFFF_FFFF_FFFF };
            let nlanes = 128 / dst_esz as usize;
            let dmask2: u64 = if dst_esz == 64 { u64::MAX } else { (1u64 << dst_esz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = lane(half, src_esz, i);
                res = set_lane(res, dst_esz, i, (v << shift) & dmask2);
            }
            self.set_q128(rd, res);
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // XTN / XTN2 (T782 Step 1c build #2): U=0, bit21=1,
        // opc5=0x05, bit10=0, bits[20:16]==0b00001. Narrow: each
        // source lane truncates to half width. The source is the
        // full 128-bit Vn (same shape as SHRN in fp_shift_imm);
        // Q=0 writes the low 64 bits (upper zeroed), Q=1 writes
        // the high 64 bits (low half preserved). SQXTN/UQXTN have
        // opc5==0x0C; SQXTUN has U=1; SHLL has opc5==0x07.
        if ((word >> 31) & 1) == 0 && u == 0 && b21 == 1 && opc5 == 0x05 && b10 == 0 && rm == 0b00001 {
            let src_esz = match size {
                0 => 16u32,
                1 => 32,
                2 => 64,
                _ => return None,
            };
            let dst_esz = src_esz / 2;
            let src = self.q128(rn);
            let nlanes = 128 / src_esz as usize;
            let dmask2: u64 = if dst_esz == 32 { u64::MAX } else { (1u64 << dst_esz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = lane(src, src_esz, i) & dmask2;
                res = set_lane(res, dst_esz, i, v);
            }
            if q {
                let lo = self.machine.cpu[0].qregs[rd][0];
                self.set_q128(rd, lo as u128 | ((res as u128) << 64));
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // UMAXV / UMINV / SMAXV / SMINV (T782 Step 1c build #2):
        // bit21=1, opc5=0x15, bit10=0, bits[20:16]==0b10000 (MAX) /
        // 0b10001 (MIN); U=1 unsigned, U=0 signed. Dest element =
        // source element (B/H/S only; size==3 has no valid form).
        // UMINP uses opc5==0x15 with bit10==1, so it does not collide.
        if b21 == 1 && opc5 == 0x15 && b10 == 0 && (rm == 0b10000 || rm == 0b10001) {
            let esz = match size {
                0 => 8u32,
                1 => 16,
                2 => 32,
                _ => return None,
            };
            let nlanes = datasize / esz as usize;
            let src = self.q128(rn) & dmask;
            let is_max = rm == 0b10000;
            let emask: u64 = if esz == 32 {
                u64::MAX
            } else {
                (1u64 << esz) - 1
            };
            let val: u64 = if u == 1 {
                let mut best = lane(src, esz, 0);
                for i in 1..nlanes {
                    let v = lane(src, esz, i);
                    best = if is_max { best.max(v) } else { best.min(v) };
                }
                best & emask
            } else {
                let sext = |v: u64| -> i64 {
                    match esz {
                        8 => (v as u8 as i8) as i64,
                        16 => (v as u16 as i16) as i64,
                        _ => (v as u32 as i32) as i64,
                    }
                };
                let mut best = sext(lane(src, esz, 0));
                for i in 1..nlanes {
                    let v = sext(lane(src, esz, i));
                    best = if is_max { best.max(v) } else { best.min(v) };
                }
                (best as u64) & emask
            };
            self.set_q64(rd, val);
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // BIT (T782 Step 1c): U=1, size=2, bit21=1, opc5=0x03,
        // bit10=1. Rd = (Vn & Vm) | (Rd_old & ~Vm): insert Vn where
        // the Vm mask is 1, keep Rd elsewhere. Sweep word 0x6ea41c62
        // (bit v2.16b, v3.16b, v4.16b, in strrchr). ORN (U=0,size=3)
        // shares this opcode but stays unclaimed. BSL (size=1) and
        // BIF (size=3) are the arms below (Build 3): they are NOT the
        // same formula as BIT — BSL selects on the OLD DESTINATION
        // (ARM ARM DDI0602 BSL pseudocode), BIF inserts where Vm is 0.
        if u == 1 && size == 2 && b21 == 1 && opc5 == 0x03 && b10 == 1 {
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let d = self.q128(rd) & dmask;
            let res = ((a & b) | (d & !b)) & dmask;
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // BSL (T782 Step 1c build #3): U=1, size=1, bit21=1,
        // opc5=0x03, bit10=1. Bitwise Select. ARM ARM DDI0602 BSL
        // pseudocode: V[d] = Vm EOR ((Vm EOR Vn) AND V[d,old]), i.e.
        // Rd = (Vn & Vd_old) | (Vm & ~Vd_old): the mask is the OLD
        // DESTINATION, not Vm — BSL is NOT the same formula as BIT
        // (an earlier draft assumed it was; the ARM ARM page settles
        // it). Sweep words 0x2e611c40 / 0x6e651cc2 (linker64).
        if u == 1 && size == 1 && b21 == 1 && opc5 == 0x03 && b10 == 1 {
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let d = self.q128(rd) & dmask;
            let res = ((a & d) | (b & !d)) & dmask;
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // BIF (T782 Step 1c build #3): U=1, size=3, bit21=1,
        // opc5=0x03, bit10=1. Bitwise Insert if False. ARM ARM
        // DDI0602 BIF pseudocode: V[d] = Vd EOR ((Vd EOR Vn) AND
        // NOT(Vm)), i.e. Rd = (Vn & ~Vm) | (Vd_old & Vm): insert Vn
        // where the Vm mask is 0, keep Rd elsewhere. Live wall:
        // 0x6ee71ca3 (bif v3.16b, v5.16b, v7.16b) in
        // __dl___strchr_aarch64 (lane G smoke-2, 153M steps).
        if u == 1 && size == 3 && b21 == 1 && opc5 == 0x03 && b10 == 1 {
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let d = self.q128(rd) & dmask;
            let res = ((a & !b) | (d & b)) & dmask;
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // Vector logic: bit21=1, opc5=0x03, bit10=1.
        // AND (U=0,size=0), BIC (U=0,size=1), ORR (U=0,size=2), EOR (U=1,size=0).
        if b21 == 1 && opc5 == 0x03 && b10 == 1 {
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let res: u128 = match (u, size) {
                (0, 0) => a & b,
                (0, 1) => a & !b,
                (0, 2) => a | b,
                (1, 0) => a ^ b,
                _ => return None,
            };
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // Compare / pairwise: U=1, bit21=1, bit10=1 for the register forms.
        if u == 1 && b21 == 1 && b10 == 1 && (opc5 == 0x11 || opc5 == 0x07 || opc5 == 0x14 || opc5 == 0x15)
        {
            let esz = match size {
                0 => 8u32,
                1 => 16,
                2 => 32,
                3 => 64,
                _ => return None,
            };
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let mut res: u128 = 0;
            if opc5 == 0x14 || opc5 == 0x15 {
                // UMAXP / UMINP: pairwise over BOTH sources. The first
                // half of the result comes from Vn pairs, the second half
                // from Vm pairs (spec §4b vectors confirm: umaxp's high
                // half is v1's pairwise max, not zero).
                let elements = nlanes / 2;
                for i in 0..elements {
                    let x = lane(a, esz, i * 2);
                    let y = lane(a, esz, i * 2 + 1);
                    let out = if opc5 == 0x14 { x.max(y) } else { x.min(y) };
                    res = set_lane(res, esz, i, out);
                }
                for i in 0..elements {
                    let x = lane(b, esz, i * 2);
                    let y = lane(b, esz, i * 2 + 1);
                    let out = if opc5 == 0x14 { x.max(y) } else { x.min(y) };
                    res = set_lane(res, esz, elements + i, out);
                }
            } else {
                // CMEQ (register, opc5==0x11) / CMHS (opc5==0x07):
                // per-lane compare, all-ones per lane if true.
                for i in 0..nlanes {
                    let av = lane(a, esz, i);
                    let bv = lane(b, esz, i);
                    let hit = if opc5 == 0x11 { av == bv } else { av >= bv };
                    let w: u128 = if hit { (1u128 << esz) - 1 } else { 0 };
                    res = set_lane(res, esz, i, w as u64);
                }
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // ADDP (vector, T782 Step 1c): U=0, bit21=1, opc5=0x17,
        // bit10=1. Pairwise add over BOTH sources: the low half of the
        // result is Vn's adjacent-pair sums, the high half Vm's. ADDV
        // (same opc5, b10==0, Rm==0b10001) is a different arm; the scalar
        // ADDP (top 0x5E, bits[28:24]==11110) never reaches this class.
        // Sweep words 0x4e22bc20 / 0x4e20bc00 (__strlen_asimd).
        // esz==64 with Q==0 has no valid form (assembler rejects .1d).
        if u == 0 && b21 == 1 && opc5 == 0x17 && b10 == 1 {
            let esz = esize_of(size);
            if esz == 64 && !q {
                return None;
            }
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let elements = nlanes / 2;
            let mut res: u128 = 0;
            for i in 0..elements {
                let out = lane(a, esz, i * 2).wrapping_add(lane(a, esz, i * 2 + 1));
                res = set_lane(res, esz, i, out);
            }
            for i in 0..elements {
                let out = lane(b, esz, i * 2).wrapping_add(lane(b, esz, i * 2 + 1));
                res = set_lane(res, esz, elements + i, out);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // CMEQ (zero): U=0, bit21=1, opc5=0x13, bit10=0, bits[20:16]==0.
        if u == 0 && b21 == 1 && opc5 == 0x13 && b10 == 0 && rm == 0 {
            let esz = match size {
                0 => 8u32,
                1 => 16,
                2 => 32,
                3 => 64,
                _ => return None,
            };
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = lane(a, esz, i);
                let out: u64 = if v == 0 { u64::MAX } else { 0 };
                let w = if out == u64::MAX {
                    (1u128 << esz) - 1
                } else {
                    0
                };
                res = set_lane(res, esz, i, w as u64);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // UZP1 / UZP2 / ZIP1 / ZIP2: U=0, bit21=0, bit10=0.
        if u == 0 && b21 == 0 && b10 == 0
            && (opc5 == 0x03 || opc5 == 0x0B || opc5 == 0x07 || opc5 == 0x0F)
        {
            let esz = match size {
                0 => 8u32,
                1 => 16,
                2 => 32,
                3 => 64,
                _ => return None,
            };
            let nlanes = datasize / esz as usize;
            let half = nlanes / 2;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = match opc5 {
                    0x03 => {
                        // UZP1: even lanes of Vn, then even lanes of Vm.
                        if i < half {
                            lane(a, esz, i * 2)
                        } else {
                            lane(b, esz, (i - half) * 2)
                        }
                    }
                    0x0B => {
                        // UZP2: odd lanes.
                        if i < half {
                            lane(a, esz, i * 2 + 1)
                        } else {
                            lane(b, esz, (i - half) * 2 + 1)
                        }
                    }
                    0x07 => {
                        // ZIP1: low halves interleaved.
                        if i % 2 == 0 {
                            lane(a, esz, i / 2)
                        } else {
                            lane(b, esz, i / 2)
                        }
                    }
                    0x0F => {
                        // ZIP2: high halves interleaved.
                        if i % 2 == 0 {
                            lane(a, esz, half + i / 2)
                        } else {
                            lane(b, esz, half + i / 2)
                        }
                    }
                    _ => return None,
                };
                res = set_lane(res, esz, i, v);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // CMHI (T782 Step 1c build #3): U=1, bit21=1, opc5=0x06,
        // bit10=1. Unsigned compare higher: per lane, Rd = all-ones
        // if Rn > Rm (unsigned) else 0. Sweep words 0x6ea03440 etc.
        // (linker64 murmur2/cityhash). esz==64 with Q==0 (.1d) has
        // no valid form (assembler rejects it) and declines.
        if u == 1 && b21 == 1 && opc5 == 0x06 && b10 == 1 {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let hit = lane(a, esz, i) > lane(b, esz, i);
                let w: u128 = if hit { (1u128 << esz) - 1 } else { 0 };
                res = set_lane(res, esz, i, w as u64);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // CMTST (T782 Step 1c build #3): U=0, bit21=1, opc5=0x11,
        // bit10=1. Bitwise test: per lane, Rd = all-ones if
        // (Rn & Rm) != 0 else 0. CMEQ (register) is U=1 with the
        // same opc5, so it does not collide. Sweep words 0x4e208c00
        // etc. (linker64). esz==64 with Q==0 declines (.1d invalid).
        if u == 0 && b21 == 1 && opc5 == 0x11 && b10 == 1 {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let hit = (lane(a, esz, i) & lane(b, esz, i)) != 0;
                let w: u128 = if hit { (1u128 << esz) - 1 } else { 0 };
                res = set_lane(res, esz, i, w as u64);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // MUL (T782 Step 1c build #3): U=0, bit21=1, opc5=0x13,
        // bit10=1. Per-lane wrapping multiply. CMEQ (zero) is the
        // same opc5 with bit10==0, Rm==0, so it does not collide.
        // Sweep words 0x4ea49c42 etc. (linker64). esz==64 with Q==0
        // declines (.1d invalid).
        if u == 0 && b21 == 1 && opc5 == 0x13 && b10 == 1 {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let out = lane(a, esz, i).wrapping_mul(lane(b, esz, i)) & lmask;
                res = set_lane(res, esz, i, out);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // MLA (T782 Step 1c build #3): U=0, bit21=1, opc5=0x12,
        // bit10=1. Multiply-add to accumulator: per lane,
        // Rd = Rd_old + Rn * Rm (wrapping). MLS (U=1) stays
        // unclaimed. Sweep words 0x4ea59462 etc. (linker64).
        // esz==64 with Q==0 declines (.1d invalid).
        if u == 0 && b21 == 1 && opc5 == 0x12 && b10 == 1 {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let d = self.q128(rd) & dmask;
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let out = lane(d, esz, i)
                    .wrapping_add(lane(a, esz, i).wrapping_mul(lane(b, esz, i)))
                    & lmask;
                res = set_lane(res, esz, i, out);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // SUB (T782 Step 1c build #3): U=1, bit21=1, opc5=0x10,
        // bit10=1. Per-lane wrapping subtract, no flags. ADD is U=0
        // with the same opc5, so it does not collide. Sweep words
        // 0x6e228402 etc. (linker64). esz==64 with Q==0 declines
        // (.1d invalid).
        if u == 1 && b21 == 1 && opc5 == 0x10 && b10 == 1 {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let out = lane(a, esz, i).wrapping_sub(lane(b, esz, i)) & lmask;
                res = set_lane(res, esz, i, out);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // UMAX (T782 Step 1c build #3): U=1, bit21=1, opc5=0x0C,
        // bit10=1. Per-lane unsigned maximum. Sweep words 0x6ea06440
        // etc. (linker64). esz==64 with Q==0 declines (.1d invalid).
        if u == 1 && b21 == 1 && opc5 == 0x0C && b10 == 1 {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let out = lane(a, esz, i).max(lane(b, esz, i));
                res = set_lane(res, esz, i, out);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // UMIN (T782 Step 1c build #3): U=1, bit21=1, opc5=0x0D,
        // bit10=1. Per-lane unsigned minimum. UADALP is the same
        // opc5 with bit10==0, Rm==0, so it does not collide. Sweep
        // words 0x6ea46c01 etc. (linker64). esz==64 with Q==0
        // declines (.1d invalid).
        if u == 1 && b21 == 1 && opc5 == 0x0D && b10 == 1 {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let out = lane(a, esz, i).min(lane(b, esz, i));
                res = set_lane(res, esz, i, out);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // UQSUB (T782 Step 1c build #3): U=1, bit21=1, opc5=0x05,
        // bit10=1. Saturating subtract: per lane, Rn - Rm floored
        // at 0. UADDLP is the same opc5 with bit10==0, Rm==0, so it
        // does not collide. Sweep words 0x6e612c42 etc. (linker64).
        // esz==64 with Q==0 declines (.1d invalid).
        if u == 1 && b21 == 1 && opc5 == 0x05 && b10 == 1 {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let av = lane(a, esz, i);
                let bv = lane(b, esz, i);
                let out = if av >= bv { av - bv } else { 0 };
                res = set_lane(res, esz, i, out);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // CMLT (zero, T782 Step 1c build #3): U=0, bit21=1,
        // opc5=0x15, bit10=0, bits[20:16]==0. Signed compare less
        // than zero: per lane, Rd = all-ones if (signed) Vn < 0
        // else 0. UMAXV/UMINV share opc5/bit10 but have Rm==16/17,
        // so they do not collide. CMLE (zero) is U=1 and stays
        // unclaimed. Sweep word 0x0ea0a800 (cmlt v0.2s, v0.2s, #0,
        // linker64). esz==64 with Q==0 declines (.1d invalid).
        if u == 0 && b21 == 1 && opc5 == 0x15 && b10 == 0 && rm == 0 {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = lane(a, esz, i);
                let neg = match esz {
                    8 => (v as u8 as i8) < 0,
                    16 => (v as u16 as i16) < 0,
                    32 => (v as u32 as i32) < 0,
                    _ => (v as i64) < 0,
                };
                let w: u128 = if neg { (1u128 << esz) - 1 } else { 0 };
                res = set_lane(res, esz, i, w as u64);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // NEG (vector, T782 Step 1c build #3): U=1, bit21=1,
        // opc5=0x17, bit10=0, bits[20:16]==0. Per-lane two's
        // complement negate. ADDV is U=0 with the same opc5,
        // Rm==0b10001; ADDP (vector) has bit10==1, so neither
        // collides. Sweep words 0x6ee0ba94 etc. (linker64).
        // esz==64 with Q==0 declines (.1d invalid).
        if u == 1 && b21 == 1 && opc5 == 0x17 && b10 == 0 && rm == 0 {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let out = lane(a, esz, i).wrapping_neg() & lmask;
                res = set_lane(res, esz, i, out);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // MVN (T782 Step 1c build #3): U=1, bit21=1, opc5=0x0B,
        // bit10=0, bits[20:16]==0, size==0. Bitwise NOT over the
        // datasize (an alias of NOT). CNT is U=0 with the same opc5,
        // so it does not collide. Sweep word 0x6e205800
        // (mvn v0.16b, v0.16b, linker64).
        if u == 1 && b21 == 1 && opc5 == 0x0B && b10 == 0 && rm == 0 && size == 0 {
            let res = !self.q128(rn) & dmask;
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // REV64 (T782 Step 1c build #3): U=0, bit21=1, opc5=0x01,
        // bit10=0, bits[20:16]==0. Reverses the element order within
        // each 64-bit word: size 0 reverses the 8 bytes, size 1 the
        // 4 halfwords, size 2 the 2 words; size 3 (.2d) has no valid
        // form (the assembler rejects it: a 64-bit element reversed
        // within its own 64-bit word is the identity). REV32 is U=1
        // with the same opc5, so it does not collide. Sweep words
        // 0x0e2008a3 etc. (linker64).
        if u == 0 && b21 == 1 && opc5 == 0x01 && b10 == 0 && rm == 0 {
            if size == 3 {
                return None;
            }
            let esz = esize_of(size);
            let src = self.q128(rn) & dmask;
            let per_word = 64 / esz as usize;
            let nwords = datasize / 64;
            let mut res: u128 = 0;
            for w in 0..nwords {
                for k in 0..per_word {
                    let v = lane(src, esz, w * per_word + k);
                    res = set_lane(res, esz, w * per_word + (per_word - 1 - k), v);
                }
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // TBL (T782 Step 1c build #3): U=0, bit21=0, bit10=0,
        // size==0, (opc5 & 0b10011)==0. Table lookup: the table is
        // registers Vn..Vn+len (len = opc5>>2, 0..3), each a full
        // 128-bit register even when Q==0 (the assembler spells the
        // table .16b in both forms); per byte i of the datasize, the
        // result byte is the table byte at index Vm[i], or 0 when
        // the index is out of range. TBX has opc5 bit 1 set, so it
        // declines; UZP/ZIP have opc5 bits 1:0 set, so they do not
        // collide; DUP-element needs bit10==1. Sweep words 0x4e026020
        // (tbl v0.16b, {v1.16b-v4.16b}, v2.16b) etc. (linker64).
        if u == 0 && b21 == 0 && b10 == 0 && size == 0 && (opc5 & 0b10011) == 0 {
            let len = (opc5 >> 2) as usize;
            let idx = self.q128(rm) & dmask;
            let total = (len + 1) * 16;
            let nbytes = datasize / 8;
            let mut res: u128 = 0;
            for i in 0..nbytes {
                let ix = lane(idx, 8, i) as usize;
                let byte: u64 = if ix < total {
                    let t = self.q128((rn + ix / 16) % 32);
                    lane(t, 8, ix % 16)
                } else {
                    0
                };
                res = set_lane(res, 8, i, byte);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // UADDW / UADDW2 (T782 Step 1c build #3): U=1, bit21=1,
        // opc5=0x02, bit10=0. Unsigned add wide: the destination is
        // ALWAYS the full 128-bit Vd (set_q128); the narrow source
        // is the LOW half (Q=0, UADDW) or HIGH half (Q=1, UADDW2)
        // of Vm at the narrow esize, zero-extended and added to the
        // wide Vn lanes. size 0/1/2 = narrow 8/16/32; size==3 has no
        // valid form (no 64-bit narrow source). Sweep words
        // 0x2e651047 (uaddw v7.4s, v2.4s, v5.4h) etc. (linker64).
        if u == 1 && b21 == 1 && opc5 == 0x02 && b10 == 0 {
            let nesz = match size {
                0 => 8u32,
                1 => 16,
                2 => 32,
                _ => return None,
            };
            let wesz = nesz * 2;
            let nlanes = 128 / wesz as usize;
            let vn = self.q128(rn);
            let vm = self.q128(rm);
            let half: u128 = if q { vm >> 64 } else { vm & 0xFFFF_FFFF_FFFF_FFFF };
            let dmask2: u64 = if wesz == 64 { u64::MAX } else { (1u64 << wesz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let out = lane(vn, wesz, i).wrapping_add(lane(half, nesz, i)) & dmask2;
                res = set_lane(res, wesz, i, out);
            }
            self.set_q128(rd, res);
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // UADDLP (T782 Step 1c build #3): U=1, bit21=1, opc5=0x05,
        // bit10=0, bits[20:16]==0. Unsigned add long pairwise: each
        // destination lane (2x esize) is the sum of an adjacent pair
        // of Vn lanes (no accumulate); the result width is the
        // datasize (set_q64/set_q128 by Q). XTN is U=0 with the same
        // opc5, Rm==1; UQSUB has bit10==1, so neither collides.
        // size 0/1/2 = 8/16/32; size==3 has no valid form. Sweep
        // words 0x6e202842 etc. (linker64).
        if u == 1 && b21 == 1 && opc5 == 0x05 && b10 == 0 && rm == 0 {
            let esz = match size {
                0 => 8u32,
                1 => 16,
                2 => 32,
                _ => return None,
            };
            let desz = esz * 2;
            let nlanes = datasize / desz as usize;
            let src = self.q128(rn) & dmask;
            let dmask2: u64 = if desz == 64 { u64::MAX } else { (1u64 << desz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let out = lane(src, esz, i * 2).wrapping_add(lane(src, esz, i * 2 + 1)) & dmask2;
                res = set_lane(res, desz, i, out);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // UADALP (T782 Step 1c build #3): U=1, bit21=1, opc5=0x0D,
        // bit10=0, bits[20:16]==0. Unsigned add long pairwise and
        // accumulate: each destination lane (2x esize) is the old
        // destination lane plus the adjacent-pair sum of Vn (the
        // UADDLP shape, accumulated). Result width is the datasize.
        // UMIN is the same opc5 with bit10==1, so it does not
        // collide. size 0/1/2 = 8/16/32; size==3 has no valid form.
        // Sweep words 0x6e206af8 (uadalp v24.8h, v23.16b) etc.
        if u == 1 && b21 == 1 && opc5 == 0x0D && b10 == 0 && rm == 0 {
            let esz = match size {
                0 => 8u32,
                1 => 16,
                2 => 32,
                _ => return None,
            };
            let desz = esz * 2;
            let nlanes = datasize / desz as usize;
            let src = self.q128(rn) & dmask;
            let dst = self.q128(rd) & dmask;
            let dmask2: u64 = if desz == 64 { u64::MAX } else { (1u64 << desz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let out = lane(dst, desz, i)
                    .wrapping_add(lane(src, esz, i * 2).wrapping_add(lane(src, esz, i * 2 + 1)))
                    & dmask2;
                res = set_lane(res, desz, i, out);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // DUP (general, T782 Step 1c build #3): U=0, bit21=0,
        // opc5=0x01, bit10=1. Duplicates a general-purpose register
        // to every lane of Vd. imm5 is one-hot (bit0->8, bit1->16,
        // bit2->32, bit3->64) with the index bits above it required
        // to be 0 (a nonzero index is not a DUP-general form).
        // Q=0 ONLY: the 128-bit (Q=1) forms are already claimed by
        // the section-24 DUP arm in lib.rs (which pins Q=1), and
        // this arm fills the documented 64-bit gap. esz==64 with
        // Q==0 (.1d) has no valid form (the assembler rejects it)
        // and declines. Wd (32-bit) sources zero-extend via read_gp;
        // Xd takes the full 64 bits (SP for Rn==31). Sweep words
        // 0x0e040d00 (dup v0.2s, w8) etc. (linker64, 25 sites).
        if u == 0 && b21 == 0 && opc5 == 0x01 && b10 == 1 && !q {
            let imm5 = (word >> 16) & 0x1F;
            let (esz, idx) = match Self::imm5_esz_idx(imm5) {
                Some(v) => v,
                None => return None,
            };
            if idx != 0 || esz == 64 {
                return None;
            }
            let val = self.read_gp(rn, false) & ((1u64 << esz) - 1);
            let nlanes = datasize / esz as usize;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                res = set_lane(res, esz, i, val);
            }
            self.set_q64(rd, res as u64);
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // INS (general, T782 Step 1c build #3): U=0, bit21=0,
        // opc5=0x03, bit10=1. Inserts a general-purpose register
        // into one lane of Vd (an alias of MOV from general). imm5
        // is one-hot (bit0->8, bit1->16, bit2->32, bit3->64) with
        // the bits above it the element index; an index past the
        // datasize declines. The vector-logic arm needs bit21==1,
        // so it does not collide; INS (element) is U=1. Wd sources
        // zero-extend via read_gp; Xd takes the full 64 bits (SP
        // for Rn==31). Sweep words 0x4e181d82 (mov v2.d[1], x12)
        // etc. (linker64, 60 sites).
        if u == 0 && b21 == 0 && opc5 == 0x03 && b10 == 1 {
            let imm5 = (word >> 16) & 0x1F;
            let (esz, idx) = match Self::imm5_esz_idx(imm5) {
                Some(v) => v,
                None => return None,
            };
            if idx >= datasize / esz as usize {
                return None;
            }
            let val = self.read_gp(rn, esz == 64);
            let mut res = self.q128(rd) & dmask;
            res = set_lane(res, esz, idx, val);
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        None
    }

    // ------------------------------------------------------------------
    // AdvSIMD shift by immediate (§6): SHL, USHR, SHRN/SHRN2, USRA.
    // esize from immh's highest set bit (1->8, 2-3->16, 4-7->32, 8-15->64).
    // ------------------------------------------------------------------
    fn fp_shift_imm(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        let q = (word >> 30) & 1 == 1;
        let u = (word >> 29) & 1;
        let immh = (word >> 19) & 0xF;
        let immb = (word >> 16) & 0x7;
        let opc5 = (word >> 11) & 0x1F;
        let b10 = (word >> 10) & 1;
        if b10 != 1 {
            return None;
        }
        let rn = ((word >> 5) & 0x1F) as usize;
        let rd = (word & 0x1F) as usize;
        let esz = match immh {
            0 => return None,
            1 => 8u32,
            2..=3 => 16,
            4..=7 => 32,
            _ => 64,
        };
        let imm = ((immh << 3) | immb) as i32;
        let datasize: usize = if q { 128 } else { 64 };
        // SHRN dest esize must be 8/16/32 (source esize is 2x dest).
        let is_shrn = u == 0 && opc5 == 0x10;
    let is_sli = u == 1 && opc5 == 0x0A;
        if is_shrn && esz > 32 {
            return None;
        }
        // UXTL / UXTL2 (T782 Step 1c build #2; Build 3 adds immh==4 /
        // .2d): U=1, opc5=0x14, immb==0, immh in {1,2,4}. Zero-extend
        // widening: the low half (Q=0) or high half (Q=1) of Vn
        // widens to the full 128-bit Vd. SXTL/SXTL2 are U=0 and stay
        // unclaimed. The guard is the oracle doc mask
        // (word & 0xAF20A400) == 0x2F00A400 extended to immh==4 (the
        // doc collision-checked .8h/.4s only; Build 3 adds .2d, 27
        // words, oracle-verified against the full audit: no IMPL
        // word matches the extended guard). Live wall: 0x6f08a786
        // (uxtl2 v6.8h, v28.16b) at 0x400cec in glibc sha256_block
        // (Step 3 rerun 14:37).
        if ((word >> 31) & 1) == 0 && u == 1 && opc5 == 0x14 && immb == 0 && (immh == 1 || immh == 2 || immh == 4) {
            let src_esz = esz;
            let dst_esz = esz * 2;
            let src = self.q128(rn);
            let half: u128 = if q { src >> 64 } else { src & 0xFFFF_FFFF_FFFF_FFFF };
            let nlanes = 128 / dst_esz as usize;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = lane(half, src_esz, i);
                res = set_lane(res, dst_esz, i, v);
            }
            self.set_q128(rd, res);
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // USRA (T782 Step 1c build #2b): U=1, opc5=0x02, b10==1.
        // Unsigned shift-right-and-accumulate: Vd = Vd + (Vn >> shift)
        // per lane, wrapping add, no flags; shift = 2*esize - imm (same
        // imm decode as USHR). SRSRA (U=0) stays unclaimed. Live wall:
        // 0x2f2d1683 (usra v3.2s, v20.2s, #19) at 0x400dbc in glibc
        // sha256_block (build #2 boot 15:44). The 4 audit words are all
        // .2s (immh 5/5/5/7, shifts 19/17/18/7); the arm is general over
        // esize like USHR.
        if u == 1 && opc5 == 0x02 {
            let s = 2 * esz as i32 - imm;
            if s <= 0 || s as u32 > esz {
                return None;
            }
            let shift = s as u32;
            let nlanes = datasize / esz as usize;
            let src = self.q128(rn) & if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFF };
            let dst = self.q128(rd) & if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFF };
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                // Shift-64 guard (Build 2c, oracle #42 §5): u64 >> 64 masks to >> 0 in release mode, so shift == esize must yield 0.
                let shifted = if shift == esz { 0 } else { lane(src, esz, i) >> shift };
                let out = lane(dst, esz, i).wrapping_add(shifted) & lmask;
                res = set_lane(res, esz, i, out);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        let shift: u32 = match (u, opc5) {
            (0, 0x0A) => {
                // SHL: shift = imm - esize.
                let s = imm - esz as i32;
                if s < 0 || s as u32 >= esz {
                    return None;
                }
                s as u32
            }
            (1, 0x0A) => {
                // SLI: shift = imm - esize (same imm decoding as SHL).
                // The low `shift` bits of the destination are preserved
                // by the caller (see the is_sli branch below).
                let s = imm - esz as i32;
                if s < 0 || s as u32 >= esz {
                    return None;
                }
                s as u32
            }
            (1, 0x00) => {
                // USHR: shift = 2*esize - imm.
                let s = 2 * esz as i32 - imm;
                if s <= 0 || s as u32 > esz {
                    return None;
                }
                s as u32
            }
            (0, 0x10) => {
                // SHRN / SHRN2: shift = 2*esize - imm.
                let s = 2 * esz as i32 - imm;
                if s <= 0 || s as u32 > esz {
                    return None;
                }
                s as u32
            }
            _ => return None,
        };
        if is_shrn {
            // Source is always the full 128-bit register, at 2*esz.
            let src_esz = esz * 2;
            let src = self.q128(rn);
            let nsrc = 128 / src_esz as usize;
            let mut narrow: u64 = 0;
            for i in 0..nsrc {
                let v = lane(src, src_esz, i);
                let narrowed = (v >> shift) & ((1u64 << esz) - 1);
                narrow = set_lane(narrow as u128, esz, i, narrowed) as u64;
            }
            if q {
                // SHRN2: high half = narrowed, low half preserved.
                let lo = self.machine.cpu[0].qregs[rd][0];
                self.set_q128(rd, lo as u128 | ((narrow as u128) << 64));
            } else {
                // SHRN: low half = narrowed, upper zeroed.
                self.set_q64(rd, narrow);
            }
        } else {
            let nlanes = datasize / esz as usize;
            let src = self.q128(rn) & if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFF };
            let dst = self.q128(rd) & if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFF };
            // Lane mask; (1<<64) would overflow a u64 shift.
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = lane(src, esz, i);
                let out = if u == 0 {
                    (v << shift) & lmask
                } else if is_sli {
                    ((v << shift) & lmask) | (lane(dst, esz, i) & ((1u64 << shift) - 1))
                } else {
                    // Shift-64 guard (Build 2c, oracle #42 §5): see USRA arm above.
                    if shift == esz { 0 } else { v >> shift }
                };
                res = set_lane(res, esz, i, out);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
        }
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // ------------------------------------------------------------------
    // LD1 (1-4 registers) / LD2 / LD4 (multiple structure).
    // opc 0x0 = LD4 interleaved, 0x8 = LD2 interleaved (Build 3),
    // 0x7/0xA/0x6/0x2 = LD1 with 1/2/3/4 registers, contiguous.
    // LD3 (opc 0x4, interleaved 3-reg) stays unimplemented and
    // declines.
    // ------------------------------------------------------------------
    fn fp_ld_multi(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        // T782 EL1: loads only (bit22==1 is L); stores go to fp_st_multi.
        if (word >> 22) & 1 == 0 {
            return None;
        }
        let q = (word >> 30) & 1 == 1;
        let rm = (word >> 16) & 0x1F;
        // bit23==1 iff a post-index form is present. No post-index with
        // a nonzero Rm is an unallocated form (declines, loud halt).
        let post_index = (word >> 23) & 1 == 1;
        if !post_index && rm != 0 {
            return None;
        }
        let opc = (word >> 12) & 0xF;
        let size = (word >> 10) & 0x3; // element size: 0=8,1=16,2=32,3=64 bits
        let rn = ((word >> 5) & 0x1F) as usize;
        let rt = (word & 0x1F) as usize;
        let (is_interleaved, nregs) = match opc {
            0x0 => (true, 4usize),
            0x8 => (true, 2),
            0x7 => (false, 1),
            0xA => (false, 2),
            0x6 => (false, 3),
            0x2 => (false, 4),
            _ => return None,
        };
        let regbytes = if q { 16usize } else { 8usize };
        let total = nregs * regbytes;
        let base = self.read_gp(rn, true);
        let mut buf = [0u8; 64];
        match self.fp_mem_load(base, &mut buf[..total]) {
            Some(Ok(())) => {}
            Some(Err(r)) => return Some(Err(r)),
            None => return None,
        }
        let data = &buf[..total];
        if is_interleaved {
            let esz_bytes = 1usize << size;
            let lanes = regbytes / esz_bytes;
            let esz = (esz_bytes * 8) as u32;
            for j in 0..nregs {
                let mut v: u128 = 0;
                for e in 0..lanes {
                    let off = (nregs * e + j) * esz_bytes;
                    let mut lane_bytes = [0u8; 8];
                    lane_bytes[..esz_bytes].copy_from_slice(&data[off..off + esz_bytes]);
                    let lv = u64::from_le_bytes(lane_bytes);
                    v = set_lane(v, esz, e, lv);
                }
                let rj = (rt + j) % 32;
                if q {
                    self.set_q128(rj, v);
                } else {
                    self.set_q64(rj, v as u64);
                }
            }
        } else {
            for j in 0..nregs {
                let chunk = &data[j * regbytes..(j + 1) * regbytes];
                let rj = (rt + j) % 32;
                if q {
                    let lo = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
                    let hi = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
                    self.machine.cpu[0].qregs[rj] = [lo, hi];
                } else {
                    let lo = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
                    self.set_q64(rj, lo);
                }
            }
        }
        // Post-index writeback, only after a successful transfer:
        // Rm==31 is the immediate form (amount = bytes transferred),
        // otherwise Rn += Xm (pre-writeback Rn, already in `base`).
        if post_index {
            let wb = if rm == 31 {
                base.wrapping_add(total as u64)
            } else {
                base.wrapping_add(self.read_gp(rm as usize, true))
            };
            self.write_gp(rn, wb, true);
        }
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // ------------------------------------------------------------------
    // T782 EL1: ST1/ST2/ST3/ST4 (multiple-structure stores). Mirror of
    // fp_ld_multi: same opc -> nregs map (0x0 = ST4 interleaved,
    // 0x8 = ST2 interleaved, 0x7/0xA/0x6/0x2 = ST1 with 1/2/3/4
    // registers, contiguous), same post-index writeback (Rm==31
    // immediate = bytes transferred, else Rn += Xm). LD3/ST3 (opc
    // 0x4, interleaved 3-reg) stay unimplemented and decline.
    // Fault order: the buffer is built first, the store runs, and the
    // writeback + PC advance happen only on success.
    // ------------------------------------------------------------------
    fn fp_st_multi(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        // Stores only (bit22==0 is L==0); loads go to fp_ld_multi.
        if (word >> 22) & 1 == 1 {
            return None;
        }
        let q = (word >> 30) & 1 == 1;
        let rm = (word >> 16) & 0x1F;
        let post_index = (word >> 23) & 1 == 1;
        if !post_index && rm != 0 {
            return None;
        }
        let opc = (word >> 12) & 0xF;
        let size = (word >> 10) & 0x3;
        let rn = ((word >> 5) & 0x1F) as usize;
        let rt = (word & 0x1F) as usize;
        let (is_interleaved, nregs) = match opc {
            0x0 => (true, 4usize),
            0x8 => (true, 2),
            0x7 => (false, 1),
            0xA => (false, 2),
            0x6 => (false, 3),
            0x2 => (false, 4),
            _ => return None,
        };
        let regbytes = if q { 16usize } else { 8usize };
        let total = nregs * regbytes;
        let base = self.read_gp(rn, true);
        let mut buf = [0u8; 64];
        if is_interleaved {
            let esz_bytes = 1usize << size;
            let lanes = regbytes / esz_bytes;
            let esz = (esz_bytes * 8) as u32;
            for j in 0..nregs {
                let v = self.q128((rt + j) % 32);
                for e in 0..lanes {
                    let off = (nregs * e + j) * esz_bytes;
                    let lv = lane(v, esz, e);
                    buf[off..off + esz_bytes].copy_from_slice(&lv.to_le_bytes()[..esz_bytes]);
                }
            }
        } else {
            for j in 0..nregs {
                let v = self.q128((rt + j) % 32);
                buf[j * regbytes..(j + 1) * regbytes]
                    .copy_from_slice(&v.to_le_bytes()[..regbytes]);
            }
        }
        match self.fp_mem_store(base, &buf[..total]) {
            Some(Ok(())) => {}
            Some(Err(r)) => return Some(Err(r)),
            None => return None,
        }
        if post_index {
            let wb = if rm == 31 {
                base.wrapping_add(total as u64)
            } else {
                base.wrapping_add(self.read_gp(rm as usize, true))
            };
            self.write_gp(rn, wb, true);
        }
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // ------------------------------------------------------------------
    // T782 Step 1c build #3: LD1R — load one single-element structure
    // and replicate to all lanes. Single-structure class
    // (bits[29:24]==001101), bits[15:12]==0xC, bit22==1 (L; L==0 is
    // ST1R, not in the manifest, declines). size = bits[11:10]
    // (00=B, 01=H, 10=S, 11=D); the lane count is datasize/esz.
    // Post-index (bit23): Rm==31 is the immediate form (amount =
    // esz_bytes), otherwise Rn += Xm. The writeback happens only
    // after a successful transfer. ST1R (L==0) declines.
    // Sweep words 0x4ddfc923 (ld1r {v3.4s}, [x9], #4) etc.
    // ------------------------------------------------------------------
    fn fp_ld1r(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        if (word & 0xBF20_0000) != 0x0D00_0000 || (word >> 22) & 1 == 0 {
            return None;
        }
        if (word >> 12) & 0xF != 0xC {
            return None;
        }
        let q = (word >> 30) & 1 == 1;
        let rm = (word >> 16) & 0x1F;
        let post_index = (word >> 23) & 1 == 1;
        if !post_index && rm != 0 {
            return None;
        }
        let size = (word >> 10) & 0x3;
        let rn = ((word >> 5) & 0x1F) as usize;
        let rt = (word & 0x1F) as usize;
        let esz_bytes = 1usize << size;
        let esz = (esz_bytes * 8) as u32;
        let datasize: usize = if q { 128 } else { 64 };
        let nlanes = datasize / esz as usize;
        let base = self.read_gp(rn, true);
        let mut buf = [0u8; 8];
        match self.fp_mem_load(base, &mut buf[..esz_bytes]) {
            Some(Ok(())) => {}
            Some(Err(r)) => return Some(Err(r)),
            None => return None,
        }
        let mut lane_bytes = [0u8; 8];
        lane_bytes[..esz_bytes].copy_from_slice(&buf[..esz_bytes]);
        let val = u64::from_le_bytes(lane_bytes);
        let mut res: u128 = 0;
        for i in 0..nlanes {
            res = set_lane(res, esz, i, val);
        }
        if q {
            self.set_q128(rt, res);
        } else {
            self.set_q64(rt, res as u64);
        }
        if post_index {
            let wb = if rm == 31 {
                base.wrapping_add(esz_bytes as u64)
            } else {
                base.wrapping_add(self.read_gp(rm as usize, true))
            };
            self.write_gp(rn, wb, true);
        }
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // ------------------------------------------------------------------
    // T782 Step 1c build #3: LD1 (single structure) — load one lane.
    // Single-structure class (bits[29:24]==001101), bit22==1 (L;
    // L==0 is ST1, not in the manifest, declines). Assembler-verified
    // field layout: size code = bits[15:14] (00=B, 01=H, 10=S/D;
    // 11 unallocated), bit13==0, bit10 distinguishes S (0) from D
    // (1) when the size code is 10, and the HIGH bit of the lane
    // index is Q: B index = (Q<<3)|bits[12:10], H = (Q<<2)|
    // bits[12:11], S = (Q<<1)|bit12, D = Q. Post-index (bit23) as
    // LD1R (immediate amount = esz_bytes). The other lanes of Vd
    // are preserved (Q=0 writes set_q64, so the upper half zeroes).
    // Sweep words 0x0d408120 (ld1 {v0.s}[0], [x9]) etc.
    // ------------------------------------------------------------------
    fn fp_ld1_single(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        if (word & 0xBF20_0000) != 0x0D00_0000 || (word >> 22) & 1 == 0 {
            return None;
        }
        let size_code = (word >> 14) & 0x3;
        if size_code == 0b11 || (word >> 13) & 1 != 0 {
            return None;
        }
        let q = (word >> 30) & 1 == 1;
        let rm = (word >> 16) & 0x1F;
        let post_index = (word >> 23) & 1 == 1;
        if !post_index && rm != 0 {
            return None;
        }
        let bit10 = (word >> 10) & 1;
        // Low bits of the lane index (the high bit is Q, per size).
        let idx_lo = match size_code {
            0 => ((word >> 10) & 0x7) as usize,
            1 => ((word >> 11) & 0x3) as usize,
            _ => ((word >> 12) & 0x1) as usize,
        };
        let (esz_bytes, index) = match size_code {
            0 => (1usize, ((q as usize) << 3) | idx_lo),
            1 => (2usize, ((q as usize) << 2) | idx_lo),
            _ => {
                if bit10 == 1 {
                    (8usize, q as usize)
                } else {
                    (4usize, ((q as usize) << 1) | idx_lo)
                }
            }
        };
        let esz = (esz_bytes * 8) as u32;
        let rn = ((word >> 5) & 0x1F) as usize;
        let rt = (word & 0x1F) as usize;
        let datasize: usize = if q { 128 } else { 64 };
        let dmask: u128 = if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFF };
        let base = self.read_gp(rn, true);
        let mut buf = [0u8; 8];
        match self.fp_mem_load(base, &mut buf[..esz_bytes]) {
            Some(Ok(())) => {}
            Some(Err(r)) => return Some(Err(r)),
            None => return None,
        }
        let mut lane_bytes = [0u8; 8];
        lane_bytes[..esz_bytes].copy_from_slice(&buf[..esz_bytes]);
        let val = u64::from_le_bytes(lane_bytes);
        let mut res = self.q128(rt) & dmask;
        res = set_lane(res, esz, index, val);
        if q {
            self.set_q128(rt, res);
        } else {
            self.set_q64(rt, res as u64);
        }
        if post_index {
            let wb = if rm == 31 {
                base.wrapping_add(esz_bytes as u64)
            } else {
                base.wrapping_add(self.read_gp(rm as usize, true))
            };
            self.write_gp(rn, wb, true);
        }
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // ------------------------------------------------------------------
    // T782 EL1: DUP (scalar, element) — AdvSIMD scalar copy class
    // (bits[28:24]==11110). Copies one lane of Vn into the scalar Vd,
    // zero-extended to 64 bits (set_q64). The word never reaches
    // fp_simd_3reg (class 0x0E), so it needs this own dispatch site.
    // imm5 uses the same one-hot decode as vector DUP; bits[22:21] do
    // NOT carry the size here (0x5e180413 has them 00), so they are not
    // checked. Q must be 1 (all assembler forms have top byte 0x5E);
    // U must be 0 (the U=1 scalar-copy forms, e.g. SMOV/UMOV, stay traps).
    // ------------------------------------------------------------------
    fn fp_scalar_dup(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        let q = (word >> 30) & 1 == 1;
        let u = (word >> 29) & 1;
        let b21 = (word >> 21) & 1;
        let imm5 = (word >> 16) & 0x1F;
        let opc5 = (word >> 11) & 0x1F;
        let b10 = (word >> 10) & 1;
        if !q || u != 0 || b21 != 0 || opc5 != 0x00 || b10 != 1 {
            return None;
        }
        let (esz, idx) = match Self::imm5_esz_idx(imm5) {
            Some(v) => v,
            None => return None,
        };
        let rn = ((word >> 5) & 0x1F) as usize;
        let rd = (word & 0x1F) as usize;
        let val = lane(self.q128(rn), esz, idx);
        self.set_q64(rd, val);
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // ------------------------------------------------------------------
    // T782 Step 1c build #3: UCVTF (scalar, vector) — AdvSIMD scalar
    // copy class (bits[28:24]==11110), Q=1, U=1, bit21=1, opc5=0x1B,
    // bit10=0. Converts the low element of Vn from unsigned integer
    // to floating-point: size==0 (S) reads the low 32 bits as u32
    // and writes an f32; size==1 (D) reads the low 64 bits as u64
    // and writes an f64. The result is a scalar (set_q64). SCVTF
    // (U=0) is the signed twin and stays unclaimed; size > 1 has no
    // valid form. Sweep words 0x7e61d800 (ucvtf d0, d0) and
    // 0x7e21d821 (ucvtf s1, s1) (linker64).
    // ------------------------------------------------------------------
    fn fp_scalar_cvt(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        let q = (word >> 30) & 1 == 1;
        let u = (word >> 29) & 1;
        let size = (word >> 22) & 0x3;
        let b21 = (word >> 21) & 1;
        let opc5 = (word >> 11) & 0x1F;
        let b10 = (word >> 10) & 1;
        if !q || u != 1 || b21 != 1 || opc5 != 0x1B || b10 != 0 {
            return None;
        }
        let rn = ((word >> 5) & 0x1F) as usize;
        let rd = (word & 0x1F) as usize;
        let bits: u64 = match size {
            0 => {
                let v = self.q128(rn) as u32;
                (v as f32).to_bits() as u64
            }
            1 => {
                let v = self.q128(rn) as u64;
                (v as f64).to_bits()
            }
            _ => return None,
        };
        self.set_q64(rd, bits);
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // ------------------------------------------------------------------
    // T782 Step 1c build #3: ADDP (scalar) — AdvSIMD scalar copy
    // class (bits[28:24]==11110), Q=1, U=0, bit21=1, Rm==0b10001,
    // opc5=0x17, bit10=0, size==3. Adds the two 64-bit lanes of Vn
    // (wrapping) into the scalar Dd. Only the .2d form exists.
    // Sweep words 0x5ef1b800 (addp d0, v0.2d) etc. (linker64
    // murmur2/cityhash, 18 sites).
    // ------------------------------------------------------------------
    fn fp_addp_scalar(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        let q = (word >> 30) & 1 == 1;
        let u = (word >> 29) & 1;
        let size = (word >> 22) & 0x3;
        let b21 = (word >> 21) & 1;
        let rm = (word >> 16) & 0x1F;
        let opc5 = (word >> 11) & 0x1F;
        let b10 = (word >> 10) & 1;
        if !q || u != 0 || size != 3 || b21 != 1 || rm != 0b10001 || opc5 != 0x17 || b10 != 0 {
            return None;
        }
        let rn = ((word >> 5) & 0x1F) as usize;
        let rd = (word & 0x1F) as usize;
        let v = self.q128(rn);
        let sum = (v as u64).wrapping_add((v >> 64) as u64);
        self.set_q64(rd, sum);
        self.advance_pc(pc);
        Some(Ok(()))
    }
}

// ---------------------------------------------------------------------------
// LDP / STP (D pairs) + §5 collision arms (expert #34: NO CAS/LSE).
// ---------------------------------------------------------------------------

impl Orchestrator {
    // ------------------------------------------------------------------
    // T782 Step 1b: LDR/STR single B/H, unsigned immediate offset.
    // Class bits[29:24] == 111101; size 00=B, 01=H; opc 00=STR,
    // 01=LDR. Q/D/S decline here and execute via §24d; unallocated
    // opc 10/11 with size != 00 declines (loud U1 halt). Loads
    // zero-extend to 128 bits (set_q64); stores write only the low
    // 1/2 bytes. Rn == 31 is SP (as §24d).
    // ------------------------------------------------------------------
    fn fp_ldst_single_bh(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        let size = (word >> 30) & 0x3;
        let opc = (word >> 22) & 0x3;
        // Only B/H single forms: opc 00/01 with size 00/01.
        if opc > 0b01 || size > 0b01 {
            return None;
        }
        let is_load = opc == 0b01;
        let nbytes: u64 = if size == 0 { 1 } else { 2 };
        let rn = ((word >> 5) & 0x1F) as usize;
        let rt = (word & 0x1F) as usize;
        let base = self.read_gp(rn, true);
        let imm12 = ((word >> 10) & 0xFFF) as u64;
        let addr = base.wrapping_add(imm12 * nbytes);
        if is_load {
            let mut buf = [0u8; 2];
            match self.fp_mem_load(addr, &mut buf[..nbytes as usize]) {
                Some(Ok(())) => {}
                Some(Err(r)) => return Some(Err(r)),
                None => return None,
            }
            let v: u64 = if nbytes == 1 {
                buf[0] as u64
            } else {
                u16::from_le_bytes(buf[..2].try_into().unwrap()) as u64
            };
            self.set_q64(rt, v);
        } else {
            let v = self.machine.cpu[0].qregs[rt][0];
            let mut buf = [0u8; 2];
            let data: &[u8] = if nbytes == 1 {
                buf[0] = v as u8;
                &buf[..1]
            } else {
                buf[..2].copy_from_slice(&(v as u16).to_le_bytes());
                &buf[..2]
            };
            match self.fp_mem_store(addr, data) {
                Some(Ok(())) => {}
                Some(Err(r)) => return Some(Err(r)),
                None => return None,
            }
        }
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // ------------------------------------------------------------------
    // T782 Step 1b: LDP/STP Q pairs with SP base (Rn == 31). U2 traps
    // these (R_LS_SP); every other pair stays on the U2 lift (T631).
    // Index modes mirror fp_ldp_stp_d with 16-byte scale; loads fill
    // both registers only after both halves load (fault-order);
    // stores translate both halves before writing either. Writeback
    // writes SP.
    // ------------------------------------------------------------------
    fn fp_ldp_stp_q_sp(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        if (word >> 25) & 0x1F != 0b10110 {
            return None;
        }
        let opc = (word >> 30) & 0x3;
        if opc != 0b10 {
            return None; // S/D pairs stay Illegal in U1; 11 unallocated.
        }
        let rn = ((word >> 5) & 0x1F) as usize;
        if rn != 31 {
            return None; // Non-SP pairs stay on the U2 lift.
        }
        let is_load = (word >> 22) & 1 == 1;
        let idx_mode = (word >> 23) & 0x3;
        let imm7 = ((word >> 15) & 0x7F) as i64;
        let imm7_sext = (imm7 << 57) >> 57;
        let rt2 = ((word >> 10) & 0x1F) as usize;
        let rt = (word & 0x1F) as usize;
        let base = self.read_gp(rn, true); // SP.
        let offset = imm7_sext * 16;
        let (addr, wb) = match idx_mode {
            0b00 => (base.wrapping_add(offset as u64), None), // Non-temporal.
            0b01 => (base, Some(base.wrapping_add(offset as u64))), // Post-index.
            0b10 => (base.wrapping_add(offset as u64), None), // Signed offset.
            0b11 => {
                let a = base.wrapping_add(offset as u64);
                (a, Some(a)) // Pre-index.
            }
            _ => unreachable!(),
        };
        if is_load {
            let mut buf = [0u8; 32];
            match self.fp_mem_load(addr, &mut buf[..16]) {
                Some(Ok(())) => {}
                Some(Err(r)) => return Some(Err(r)),
                None => return None,
            }
            match self.fp_mem_load(addr.wrapping_add(16), &mut buf[16..32]) {
                Some(Ok(())) => {}
                Some(Err(r)) => return Some(Err(r)),
                None => return None,
            }
            let lo = u64::from_le_bytes(buf[0..8].try_into().unwrap());
            let hi = u64::from_le_bytes(buf[8..16].try_into().unwrap());
            let lo2 = u64::from_le_bytes(buf[16..24].try_into().unwrap());
            let hi2 = u64::from_le_bytes(buf[24..32].try_into().unwrap());
            self.set_q128(rt, lo as u128 | ((hi as u128) << 64));
            self.set_q128(rt2, lo2 as u128 | ((hi2 as u128) << 64));
        } else {
            let lo = self.machine.cpu[0].qregs[rt][0];
            let hi = self.machine.cpu[0].qregs[rt][1];
            let lo2 = self.machine.cpu[0].qregs[rt2][0];
            let hi2 = self.machine.cpu[0].qregs[rt2][1];
            // Translate both halves before writing either (mirrors §24).
            let pa1 = match self.translate_data_orch(addr, Access::Write) {
                Ok(p) => p,
                Err(r) => return Some(Err(r)),
            };
            let pa2 = match self.translate_data_orch(addr.wrapping_add(16), Access::Write) {
                Ok(p) => p,
                Err(r) => return Some(Err(r)),
            };
            let off1 = match self.ram_offset(pa1, 16) {
                Ok(o) => o,
                Err(_) => return None,
            };
            let off2 = match self.ram_offset(pa2, 16) {
                Ok(o) => o,
                Err(_) => return None,
            };
            if is_kernel_text_va(addr) {
                self.invalidate_code_cache();
            }
            self.machine.ram[off1..off1 + 8].copy_from_slice(&lo.to_le_bytes());
            self.machine.ram[off1 + 8..off1 + 16].copy_from_slice(&hi.to_le_bytes());
            self.machine.ram[off2..off2 + 8].copy_from_slice(&lo2.to_le_bytes());
            self.machine.ram[off2 + 8..off2 + 16].copy_from_slice(&hi2.to_le_bytes());
        }
        if let Some(wbaddr) = wb {
            self.write_gp(rn, wbaddr, true);
        }
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // LDP / STP D: unsigned offset, pre-index, post-index. Q pairs stay
    // on the U2 path (top byte 0xAC/0xAD is excluded by the caller guard).
    fn fp_ldp_stp_d(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        let is_load = (word >> 22) & 1 == 1;
        let bit24 = (word >> 24) & 1;
        let bit23 = (word >> 23) & 1;
        let imm7 = ((word >> 15) & 0x7F) as i64;
        let imm7_sext = (imm7 << 57) >> 57;
        let rt2 = ((word >> 10) & 0x1F) as usize;
        let rn = ((word >> 5) & 0x1F) as usize;
        let rt = (word & 0x1F) as usize;
        let base = self.read_gp(rn, true);
        // bit24==1,bit23==0: unsigned offset. bit24==1,bit23==1: pre-index.
        // bit24==0,bit23==1: post-index. bit24==0,bit23==0 is invalid.
        let (addr, wb) = if bit24 == 1 && bit23 == 0 {
            (base.wrapping_add((imm7 as u64).wrapping_mul(8)), None)
        } else if bit24 == 1 && bit23 == 1 {
            let a = base.wrapping_add((imm7_sext as u64).wrapping_mul(8));
            (a, Some(a))
        } else if bit24 == 0 && bit23 == 1 {
            (base, Some(base.wrapping_add((imm7_sext as u64).wrapping_mul(8))))
        } else {
            return None;
        };
        if is_load {
            // Load both halves before writing either register, so a fault
            // on the second half leaves no partial register update.
            let lo = match self.fp_load_u64(addr) {
                Some(Ok(v)) => v,
                Some(Err(r)) => return Some(Err(r)),
                None => return None,
            };
            let hi = match self.fp_load_u64(addr.wrapping_add(8)) {
                Some(Ok(v)) => v,
                Some(Err(r)) => return Some(Err(r)),
                None => return None,
            };
            self.set_q64(rt, lo);
            self.set_q64(rt2, hi);
        } else {
            let lo = self.machine.cpu[0].qregs[rt][0];
            let hi = self.machine.cpu[0].qregs[rt2][0];
            // Translate both halves before writing either (mirrors §24).
            let pa1 = match self.translate_data_orch(addr, Access::Write) {
                Ok(p) => p,
                Err(r) => return Some(Err(r)),
            };
            let pa2 = match self.translate_data_orch(addr.wrapping_add(8), Access::Write) {
                Ok(p) => p,
                Err(r) => return Some(Err(r)),
            };
            let off1 = match self.ram_offset(pa1, 8) {
                Ok(o) => o,
                Err(_) => return None,
            };
            let off2 = match self.ram_offset(pa2, 8) {
                Ok(o) => o,
                Err(_) => return None,
            };
            if is_kernel_text_va(addr) {
                self.invalidate_code_cache();
            }
            self.machine.ram[off1..off1 + 8].copy_from_slice(&lo.to_le_bytes());
            self.machine.ram[off2..off2 + 8].copy_from_slice(&hi.to_le_bytes());
        }
        if let Some(wbaddr) = wb {
            self.write_gp(rn, wbaddr, true);
        }
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // ------------------------------------------------------------------
    // §5 collision forms as real arms: pre-index LDR/STR, post-index
    // LDR/STR, register-offset LDR/STR (Q/D/S/B/H). Unscaled (mode 00,
    // bit21=0) belongs to §24 and returns None here; the §5 guard in
    // §24 (applied at the call site) rejects the excluded forms there.
    // T782 Step 1b: size==0 is Q only when opc bit23==1; with bit23==0
    // it is B (1 byte) — the old code loaded/stored 16 bytes for B
    // (silent B→Q corruption; 4 live sites in init-bionic).
    // ------------------------------------------------------------------
    fn fp_ldst_unscaled(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        let size = (word >> 30) & 0x3;
        // opc bit23: 1 = Q form (size 00), 0 = B/H/S/D. Without this
        // bit, B (size 00, opc 00/01) collides with Q (size 00,
        // opc 10/11) — the §5 lesson, applied here (T782 Step 1b).
        let opc1 = (word >> 23) & 1;
        let is_load = (word >> 22) & 1 == 1;
        let regoff = (word >> 21) & 1 == 1;
        let mode = (word >> 10) & 0x3;
        if regoff {
            if mode != 0b10 {
                return None;
            }
        } else {
            match mode {
                0b11 | 0b01 => {}
                _ => return None, // 00 = §24 unscaled; 10 = reserved.
            }
        }
        let nbytes: u64 = match (size, opc1) {
            (0, 1) => 16, // Q
            (0, 0) => 1,  // B (was 16: silent B→Q corruption)
            (1, _) => 2,  // H
            (2, _) => 4,  // S
            (3, _) => 8,  // D
            _ => return None,
        };
        let rn = ((word >> 5) & 0x1F) as usize;
        let rt = (word & 0x1F) as usize;
        let base = self.read_gp(rn, true);
        let (addr, wb) = if regoff {
            let rm = ((word >> 16) & 0x1F) as usize;
            let option = (word >> 13) & 0x7;
            let s = (word >> 12) & 1 == 1;
            let idx = match option {
                0b011 => self.read_gp(rm, true), // LSL: 64-bit index.
                0b010 => self.read_gp(rm, false), // UXTX: 32-bit index.
                // T782 Step 1b: SXTW sign-extends Wm; SXTX is a 64-bit
                // index (same as LSL with S applied below).
                0b110 => ((self.read_gp(rm, false) as u32 as i32) as i64) as u64,
                0b111 => self.read_gp(rm, true),
                _ => return None,
            };
            let shift = if s { nbytes.trailing_zeros() } else { 0 };
            (
                base.wrapping_add(idx.wrapping_shl(shift)),
                None,
            )
        } else {
            let imm9 = ((word >> 12) & 0x1FF) as i64;
            let imm9 = (imm9 << 55) >> 55;
            match mode {
                0b11 => {
                    let a = base.wrapping_add(imm9 as u64);
                    (a, Some(a))
                }
                0b01 => (base, Some(base.wrapping_add(imm9 as u64))),
                _ => return None,
            }
        };
        if is_load {
            let mut buf = [0u8; 16];
            match self.fp_mem_load(addr, &mut buf[..nbytes as usize]) {
                Some(Ok(())) => {}
                Some(Err(r)) => return Some(Err(r)),
                None => return None,
            }
            match nbytes {
                16 => {
                    let lo = u64::from_le_bytes(buf[0..8].try_into().unwrap());
                    let hi = u64::from_le_bytes(buf[8..16].try_into().unwrap());
                    self.set_q128(rt, lo as u128 | ((hi as u128) << 64));
                }
                8 => {
                    let v = u64::from_le_bytes(buf[0..8].try_into().unwrap());
                    self.set_q64(rt, v);
                }
                4 => {
                    let v = u32::from_le_bytes(buf[0..4].try_into().unwrap());
                    self.set_q64(rt, v as u64);
                }
                2 => {
                    let v = u16::from_le_bytes(buf[0..2].try_into().unwrap());
                    self.set_q64(rt, v as u64);
                }
                1 => {
                    self.set_q64(rt, buf[0] as u64);
                }
                _ => return None,
            }
        } else {
            match nbytes {
                16 => {
                    let lo = self.machine.cpu[0].qregs[rt][0];
                    let hi = self.machine.cpu[0].qregs[rt][1];
                    let mut buf = [0u8; 16];
                    buf[0..8].copy_from_slice(&lo.to_le_bytes());
                    buf[8..16].copy_from_slice(&hi.to_le_bytes());
                    match self.fp_mem_store(addr, &buf) {
                        Some(Ok(())) => {}
                        Some(Err(r)) => return Some(Err(r)),
                        None => return None,
                    }
                }
                8 => {
                    let v = self.machine.cpu[0].qregs[rt][0];
                    match self.fp_mem_store(addr, &v.to_le_bytes()) {
                        Some(Ok(())) => {}
                        Some(Err(r)) => return Some(Err(r)),
                        None => return None,
                    }
                }
                4 => {
                    let v = self.machine.cpu[0].qregs[rt][0] as u32;
                    match self.fp_mem_store(addr, &v.to_le_bytes()) {
                        Some(Ok(())) => {}
                        Some(Err(r)) => return Some(Err(r)),
                        None => return None,
                    }
                }
                2 => {
                    let v = self.machine.cpu[0].qregs[rt][0] as u16;
                    match self.fp_mem_store(addr, &v.to_le_bytes()) {
                        Some(Ok(())) => {}
                        Some(Err(r)) => return Some(Err(r)),
                        None => return None,
                    }
                }
                1 => {
                    let v = self.machine.cpu[0].qregs[rt][0] as u8;
                    match self.fp_mem_store(addr, &[v]) {
                        Some(Ok(())) => {}
                        Some(Err(r)) => return Some(Err(r)),
                        None => return None,
                    }
                }
                _ => return None,
            }
        }
        if let Some(wbaddr) = wb {
            self.write_gp(rn, wbaddr, true);
        }
        self.advance_pc(pc);
        Some(Ok(()))
    }

}
