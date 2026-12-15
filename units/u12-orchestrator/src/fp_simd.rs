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
    // T782 Step 1c build #4: FP 3-source (FMADD/FMSUB/FNMADD/FNMSUB,
    // top byte 0x1F) and scalar by-element (FMUL, top byte 0x5F; the
    // U=1 twin 0x7F is included so the dispatch can decline it loud
    // rather than mis-route it). The scalar-shift class shares
    // 0x5F/0x7F but is NOT implemented (SHL-scalar stays a trap);
    // exec declines it.
    if (word & 0xFF00_0000) == 0x1F00_0000
        || (word & 0xFF00_0000) == 0x5F00_0000
        || (word & 0xFF00_0000) == 0x7F00_0000
    {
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
    // bits[29:24]==001101. Build #4 widens the mask to the whole
    // class (bit21 is part of the register-count encoding: LD2/LD4
    // and LD2R/LD4R have bit21==1, so the old mask's bit21==0 pin
    // excluded them). The multi-structure mask above excludes this
    // class by the class bits (assembler-verified).
    if (word & 0xBF00_0000) == 0x0D00_0000 {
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
    // LDP/STP S pairs (T782 Step 1c build #4): top byte 0x2C/0x2D.
    // STNP-S (bit24==0, bit23==0) is the non-temporal form and is
    // handled by fp_ldp_stp_s.
    if (word & 0xFF00_0000) == 0x2C00_0000 || (word & 0xFF00_0000) == 0x2D00_0000 {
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
    // T782 B18: FP/SIMD load/store literal (LDR S/D/Q,
    // bits[29:24] == 011100). Exec claims opc 00/01/10; opc 11
    // declines and halts loud via U1 (unallocated).
    if (word >> 24) & 0x3F == 0x1C {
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

    /// Data-processing GP read: r31 is XZR (T792 group c). Only
    /// load/store base/writeback addressing names SP; FP/SIMD
    /// data-processing (FMOV, INS, UMOV, FCVT dest, SCVTF source)
    /// and register-offset index Rm name XZR.
    #[inline]
    fn read_gp_xzr(&self, r: usize, is64: bool) -> u64 {
        if r == 31 {
            0
        } else if is64 {
            self.machine.cpu[0].regs[r]
        } else {
            self.machine.cpu[0].regs[r] as u32 as u64
        }
    }

    /// Data-processing GP write: r31 is XZR, write dropped (T792 c).
    #[inline]
    fn write_gp_xzr(&mut self, r: usize, v: u64, is64: bool) {
        if r != 31 {
            if is64 {
                self.machine.cpu[0].regs[r] = v;
            } else {
                self.machine.cpu[0].regs[r] = v as u32 as u64;
            }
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
            let cva = va.wrapping_add(off as u64);
            // T782 Build 10: clamp the chunk to the 4K page remainder
            // so a transfer straddling a page boundary translates each
            // page separately; the old min(8, ...) chunk read the tail
            // from the physical page after the first page instead of
            // the mapped second page (expert #55).
            let page_rem = 0x1000u64 - (cva & 0xFFF);
            let chunk = core::cmp::min(8, buf.len() - off).min(page_rem as usize);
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

    /// Chunked guest store. Same contract as `fp_mem_load`, plus
    /// fault-order atomicity: every chunk is translated and
    /// bounds-checked BEFORE any byte is written, so a fault on a later
    /// page leaves no partial write behind.
    fn fp_mem_store(&mut self, va: u64, data: &[u8]) -> Option<Result<(), HaltReason>> {
        // T782 Build 10: chunk clamped to the 4K page remainder (see
        // fp_mem_load); the old min(8, ...) chunk wrote a straddling
        // tail onto the physical page after the first page instead of
        // the mapped second page (property-area corruption, expert #55).
        // Phase 1: translate + bounds-check ALL chunks.
        let mut off = 0usize;
        let mut any_kernel_text = is_kernel_text_va(va);
        while off < data.len() {
            let cva = va.wrapping_add(off as u64);
            let page_rem = 0x1000u64 - (cva & 0xFFF);
            let chunk = core::cmp::min(8, data.len() - off).min(page_rem as usize);
            if !any_kernel_text && is_kernel_text_va(cva) {
                any_kernel_text = true;
            }
            match self.translate_data_orch(cva, Access::Write) {
                Ok(pa) => match self.ram_offset(pa, chunk as u64) {
                    Ok(_) => {}
                    Err(_) => return None,
                },
                Err(r) => return Some(Err(r)),
            }
            off += chunk;
        }
        if any_kernel_text {
            self.invalidate_code_cache();
        }
        // Phase 2: all pages validated; re-translate (TLB-hot) and write.
        let mut off = 0usize;
        while off < data.len() {
            let cva = va.wrapping_add(off as u64);
            let page_rem = 0x1000u64 - (cva & 0xFFF);
            let chunk = core::cmp::min(8, data.len() - off).min(page_rem as usize);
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

/// Sign-extend the low `esize` bits of `v` to i64. `v` must already be
/// masked to `esize` bits (as `lane` returns). Build #4 (SMAX/SMIN,
/// widening SUBL, SSHLL).
#[inline]
fn sext(v: u64, esize: u32) -> i64 {
    if esize >= 64 {
        v as i64
    } else {
        ((v << (64 - esize)) as i64) >> (64 - esize)
    }
}

/// Saturating signed add at `wesz` bits (SADDL/SADDW, Build #13):
/// (a + b) clamped to the signed `wesz`-bit range. Computed in
/// i128 so a 64-bit-wide sum cannot wrap before the clamp; the
/// result is masked to `wesz` bits (two's complement).
fn sat_add_wide(a: i64, b: i64, wesz: u32) -> u64 {
    let sum = a as i128 + b as i128;
    let lo = -(1i128 << (wesz - 1));
    let hi = (1i128 << (wesz - 1)) - 1;
    let c = sum.clamp(lo, hi);
    c as u64 & if wesz == 64 { u64::MAX } else { (1u64 << wesz) - 1 }
}

/// Convert f32 to f16 bit pattern, round-to-nearest-even. The box
/// toolchain (rustc 1.98.1) rejects the `f16` type as unstable
/// (E0658, probed standalone 2026-12-02), so half-precision is done
/// by hand here; B12 uses no `f16` anywhere. NaN -> quiet NaN
/// (0x7E00, sign preserved), Inf preserved, overflow -> Inf,
/// underflow -> subnormal or zero.
fn f32_to_f16_bits(x: f32) -> u16 {
    let b = x.to_bits();
    let sign = ((b >> 16) & 0x8000) as u16;
    let exp = ((b >> 23) & 0xFF) as i32;
    let mant = b & 0x7F_FFFF;
    if exp == 0xFF {
        return if mant == 0 { sign | 0x7C00 } else { sign | 0x7E00 };
    }
    // f16 exponent field, biased by 15: e = exp - 127 + 15.
    let e = exp - 112;
    if e >= 31 {
        return sign | 0x7C00;
    }
    if e <= 0 {
        // Subnormal f16 (or zero): value = mant10 * 2^-24 with
        // mant10 = round((mant | 0x800000) >> (14 - e)). e < -10
        // rounds to zero; e == 0 can round up to 0x400, which is
        // exactly the normal encoding with exponent field 1.
        if e < -10 {
            return sign;
        }
        let m = mant | 0x80_0000;
        let shift = (14 - e) as u32;
        let half = 1u32 << (shift - 1);
        let mut v = m >> shift;
        let rem = m & ((1u32 << shift) - 1);
        if rem > half || (rem == half && (v & 1) == 1) {
            v += 1;
        }
        return sign | (v as u16);
    }
    // Normal f16: round the 23-bit mantissa to 10 bits, ties to even.
    let mut v = (mant >> 13) as u16;
    let rem = mant & 0x1FFF;
    if rem > 0x1000 || (rem == 0x1000 && (v & 1) == 1) {
        v += 1;
        if v == 0x400 {
            // Mantissa overflow bumps the exponent; 31 means Inf.
            if e + 1 >= 31 {
                return sign | 0x7C00;
            }
            return sign | (((e + 1) as u16) << 10);
        }
    }
    sign | (((e as u16) << 10) | v)
}

/// Expand an f16 bit pattern to f32 (exact). Inverse of
/// `f32_to_f16_bits` for every finite value; NaN/Inf preserved.
fn f16_bits_to_f32(b: u16) -> f32 {
    let sign = ((b as u32) & 0x8000) << 16;
    let exp = ((b as u32) >> 10) & 0x1F;
    let mant = (b as u32) & 0x3FF;
    if exp == 0 {
        if mant == 0 {
            return f32::from_bits(sign);
        }
        // Subnormal: normalize by shifting left until bit 10 sets.
        let mut e = -14i32;
        let mut m = mant;
        while m & 0x400 == 0 {
            m <<= 1;
            e -= 1;
        }
        let fexp = (e + 127) as u32;
        return f32::from_bits(sign | (fexp << 23) | ((m & 0x3FF) << 13));
    }
    if exp == 31 {
        return f32::from_bits(sign | 0x7F80_0000 | (mant << 13));
    }
    let fexp = exp + 112; // exp - 15 + 127
    f32::from_bits(sign | (fexp << 23) | (mant << 13))
}

/// Carryless (GF(2) polynomial) product of two 8-bit values -> 16-bit.
/// PMULL (T782 Step 1c build #7): the 8-bit form multiplies each
/// source byte pair as a polynomial over GF(2) (XOR instead of add,
/// no carries); the result is always 16 bits (0xFF * 0xFF = 0x5555).
#[inline]
fn clmul8(a: u64, b: u64) -> u64 {
    let mut res: u64 = 0;
    let mut x = a;
    let mut y = b;
    while y != 0 {
        if y & 1 != 0 {
            res ^= x;
        }
        x <<= 1;
        y >>= 1;
    }
    res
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
        // T782 B17: scalar FCVT from FP16 (top byte 0x1E, type
        // bits[23:22]==3). The 0x1E gate above excludes bit23==1,
        // so H-source words never reach fp_scalar; this narrow
        // carve-out has its own top-byte gate.
        if (word & 0xFF00_0000) == 0x1E00_0000 {
            if let Some(r) = self.fp_scalar_fcvt_h(word, pc) {
                return Some(r);
            }
        }
        // T782 Build 16: FABD (scalar) — Rd = |Rn - Rm|. Top byte
        // 0x7E, NOT the 0x1E FP 2-source class: bits[31:29] == 011,
        // type bits[23:22] == 10 (S) / 11 (D), opcode bits[15:10]
        // 110101 (6-bit opcode; bits[11:10] are 01).
        // Assembler-verified: fabd s0,s0,s1 = 0x7ea1d400 (the halt
        // word), fabd d0,d0,d1 = 0x7ee1d400; no H form. Reachable:
        // is_fp_simd_word already admits 0x7E via the scalar-copy
        // class gate ((word>>24)&0x1F == 0x1E, bits[28:24] == 11110),
        // and this arm sits BEFORE that block so FABD is claimed
        // here instead of being declined into the section-24/U1 halt.
        // CORRECTED 2026-12-02: the first-draft guard used mask
        // 0xFF80_0000 against 0x7E00_0000, but the mask includes
        // bit23, which is 1 in every FABD word (type 10/11), so the
        // masked value is 0x7E80_0000 and the arm never fired (found
        // by the failing t782b16_fabd_scalar_executes test — the
        // word fell through to the U2 R_FP_FABD trap). Top-byte
        // mask now; fp_fabd_scalar applies the exact mask.
        if (word & 0xFF00_0000) == 0x7E00_0000 {
            if let Some(r) = self.fp_fabd_scalar(word, pc) {
                return Some(r);
            }
        }
        // T782 Step 1c build #4: FP 3-source (FMADD/FMSUB/FNMADD/
        // FNMSUB, top byte 0x1F) and scalar by-element (FMUL, top
        // bytes 0x5F/0x7F). The scalar-shift class shares 0x5F/0x7F;
        // fp_scalar_byelem declines it; fp_scalar_shift (T782 B17)
        // claims it below.
        if (word & 0xFF00_0000) == 0x1F00_0000 {
            if let Some(r) = self.fp_scalar_3src(word, pc) {
                return Some(r);
            }
        }
        if (word & 0xFF00_0000) == 0x5F00_0000 || (word & 0xFF00_0000) == 0x7F00_0000 {
            if let Some(r) = self.fp_scalar_byelem(word, pc) {
                return Some(r);
            }
            // T782 B17: scalar shift by immediate (SHL/USHR, D form).
            if let Some(r) = self.fp_scalar_shift(word, pc) {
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
            // T782 Step 1c build #4: vector by-element (FMUL).
            // fp_shift_imm declines b10==0 words, so they fall here.
            if let Some(r) = self.fp_byelem(word, pc) {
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
        // decline inside those functions and fall through). Build #4:
        // stores go to fp_st1_single; the mask is widened (bit21 is
        // part of the register-count encoding, so LD2/LD4 and
        // LD2R/LD4R have bit21==1).
        if (word & 0xBF00_0000) == 0x0D00_0000 {
            if (word >> 22) & 1 == 1 {
                if let Some(r) = self.fp_ld1r(word, pc) {
                    return Some(r);
                }
                if let Some(r) = self.fp_ld1_single(word, pc) {
                    return Some(r);
                }
            } else if let Some(r) = self.fp_st1_single(word, pc) {
                return Some(r);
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
            // Build #4: FCVTZS/FCVTZU (scalar, integer, FP dest) and
            // FADDP (scalar). fp_scalar_cvt declines them (Rm==1 is
            // UCVTF/SCVTF; FADDP has Rm==16; FCVTZS/ZU has opc5==0x17
            // with size==2/3).
            if let Some(r) = self.fp_scalar_fcvt(word, pc) {
                return Some(r);
            }
            if let Some(r) = self.fp_faddp_scalar(word, pc) {
                return Some(r);
            }
            // Build #13: CMHI (scalar, D) — the scalar compare arm.
            if let Some(r) = self.fp_scalar_cmp(word, pc) {
                return Some(r);
            }
        }
        // LDP / STP D pairs.
        if (word & 0xFF00_0000) == 0x6C00_0000 || (word & 0xFF00_0000) == 0x6D00_0000 {
            if let Some(r) = self.fp_ldp_stp_d(word, pc) {
                return Some(r);
            }
        }
        // LDP / STP S pairs (T782 Step 1c build #4).
        if (word & 0xFF00_0000) == 0x2C00_0000 || (word & 0xFF00_0000) == 0x2D00_0000 {
            if let Some(r) = self.fp_ldp_stp_s(word, pc) {
                return Some(r);
            }
        }
        // T782 B18: FP LDR literal (LDR S/D/Q, [PC, #imm]).
        if (word >> 24) & 0x3F == 0x1C {
            if let Some(r) = self.fp_ldr_literal(word, pc) {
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
        // Fixed-point FCVTZS / FCVTZU (T782 Step 1c build #4): the
        // fixed-point form uses a DIFFERENT type field from the
        // 1-source FP ops — bits[22:21] is 2 (D source) or 0 (S
        // source), so the `is_d` match below (which requires typ 1
        // or 3) would reject it. This arm runs BEFORE that match.
        // rmode==3 (toward zero), op3==0 (FCVTZS) / 1 (FCVTZU),
        // sub6 = scale != 0, fbits = 64 - scale. Value =
        // trunc(fp * 2^fbits), saturating at the destination width.
        // Bit21==0 is what distinguishes the fixed-point form from
        // the regular FP ops (which always have bit21==1), so this
        // arm cannot steal a 1-source/2-source word.
        // Assembler-verified: fcvtzs w8, d0, #24 = 0x1e58a008
        // (scale 40, fbits 24), fcvtzu x0, d0, #10 = 0x9e59d800
        // (scale 54, fbits 10), fcvtzs w0, s0, #10 = 0x1e18d800.
        // S-source fixed-point requires scale >= 32 (the assembler
        // enforces fbits 1..32 for S, so scale = 64 - fbits is 32..63;
        // D-source allows scale 1..63). The Q=0 scalar DUP word
        // 0x1e180413 has typ==0, rmode==3, op3==0 but scale 1, so it
        // must NOT be claimed here — without the scale >= 32 bound
        // this arm steals it (found by the t782_el1_fail_closed
        // regression, 2026-12-01).
        if ((typ == 2 && sub6 != 0x00) || (typ == 0 && sub6 >= 32))
            && rmode == 3
            && (op3 == 0 || op3 == 1)
        {
            let is_unsigned = op3 == 1;
            let is_d = typ == 2;
            let fbits = 64u32 - sub6;
            let scale = 2f64.powi(fbits as i32);
            let val: u64 = if is_d {
                let f = f64::from_bits(self.machine.cpu[0].qregs[rn][0]);
                let t = (f * scale).trunc();
                match (is_unsigned, sf) {
                    (false, true) => t as i64 as u64,
                    (false, false) => t as i32 as i64 as u64,
                    (true, true) => t as u64,
                    (true, false) => t as u32 as u64,
                }
            } else {
                let f = f32::from_bits(self.machine.cpu[0].qregs[rn][0] as u32);
                let t = (f as f64 * scale).trunc();
                match (is_unsigned, sf) {
                    (false, true) => t as i64 as u64,
                    (false, false) => t as i32 as i64 as u64,
                    (true, true) => t as u64,
                    (true, false) => t as u32 as u64,
                }
            };
            self.write_gp_xzr(rd, val, sf);
            self.advance_pc(pc);
            return Some(Ok(()));
        }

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
        // FMAX (opc 4), FMIN (opc 5), FMAXNM (opc 6), FMINNM
        // (opc 7) and FNMUL (opc 8) are implemented in Build 4.
        // CORRECTED 2026-12-01: the NaN convention is the other way
        // round from the first draft — FMAX/FMIN propagate NaN
        // (either operand NaN => the default NaN), while FMAXNM/
        // FMINNM ignore a single NaN (return the other operand;
        // both NaN => NaN). Rust's f64::max/min already implements
        // the FMAXNM/FMINNM rule, so FMAX/FMIN are a manual
        // is_nan check plus max/min. (f64::maximum/minimum would
        // be the FMAX/FMIN rule, but they are unstable in this
        // toolchain, so they are not used.) The -0/+0 edge is
        // handled by Rust max/min (max(-0,+0)=+0, min(-0,+0)=-0);
        // the oracle only distinguishes Continue from Halt.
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
                    4 => {
                        if a.is_nan() || b.is_nan() {
                            f64::NAN
                        } else {
                            a.max(b)
                        }
                    }
                    5 => {
                        if a.is_nan() || b.is_nan() {
                            f64::NAN
                        } else {
                            a.min(b)
                        }
                    }
                    6 => a.max(b),
                    7 => a.min(b),
                    8 => -(a * b),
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
                    4 => {
                        if a.is_nan() || b.is_nan() {
                            f32::NAN
                        } else {
                            a.max(b)
                        }
                    }
                    5 => {
                        if a.is_nan() || b.is_nan() {
                            f32::NAN
                        } else {
                            a.min(b)
                        }
                    }
                    6 => a.max(b),
                    7 => a.min(b),
                    8 => -(a * b),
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
        // FCCMP / FCCMPE (T782 Step 1c build #13, build7-queue
        // 09-fccmp.md): b11_10==1, cond in bits[15:12], nzcv
        // immediate in bits[3:0], bit4 selects FCCMPE (signalling
        // NaN — same behaviour here, the engine models no FP
        // exceptions, as for FCMP/FCMPE above). If the condition
        // holds, NZCV is set from the FP comparison (quiet NaN ->
        // unordered, via fcmp_nzcv_lt_eq_gt_unordered); if it does
        // NOT hold, ARM64 sets NZCV from the 4-bit immediate:
        // NZCV = nzcv << 28 (CORRECTED 2026-12-02: the queue
        // sketch's "NZCV is unchanged" is wrong — DDI 0487 FCCMP:
        // "if the condition is FALSE, PSTATE.<N,Z,C,V> is set to
        // the nzcv immediate"). Assembler-verified: fccmp s0, s0,
        // #1, pl = 0x1e205401, fccmp d0, d1, #8, lt = 0x1e61b408,
        // fccmpe s0, s1, #0, eq = 0x1e210410. cond 14/15 (AL/NV)
        // are unallocated for FCCMP and decline (loud halt).
        if b11_10 == 1 {
            let cond = ((word >> 12) & 0xF) as u8;
            if cond >= 14 {
                return None;
            }
            let nzcv = if condition_holds(cond, self.machine.cpu[0].pstate) {
                let a_lo = self.machine.cpu[0].qregs[rn][0];
                if is_d {
                    let a = f64::from_bits(a_lo);
                    let b = f64::from_bits(self.machine.cpu[0].qregs[rm][0]);
                    fcmp_nzcv_lt_eq_gt_unordered(a.partial_cmp(&b))
                } else {
                    let a = f32::from_bits(a_lo as u32);
                    let b = f32::from_bits(self.machine.cpu[0].qregs[rm][0] as u32);
                    fcmp_nzcv_lt_eq_gt_unordered(a.partial_cmp(&b))
                }
            } else {
                ((word & 0xF) << 28) as u64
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
            self.write_gp_xzr(rd, val, sf);
            self.advance_pc(pc);
            return Some(Ok(()));
        }
        // FCVTAS / FCVTAU (T782 Step 1c build #4): rmode==0, op3==4/5,
        // sub6==0x00 — round to nearest, ties away from zero, then
        // saturating convert to the GP register. CORRECTED 2026-12-01:
        // the rmode is 0, not 2 (assembler-verified: fcvtas x0, d0
        // = 0x9e640000 has rmode bits[20:19] = 0; the first draft
        // misread bits[21:20]). This arm must precede the rmode==1||2
        // arm below, which returns None on op3==4/5. Sweep words:
        // 0x9e640000 (fcvtas x0, d0), 0x9e240000 (fcvtas w0, s0),
        // 0x9e640008, 0x9e640049, 0x9e640009, 0x9e6400a9 (libm
        // tgamma/j0f/acos).
        if rmode == 0 && (op3 == 4 || op3 == 5) && sub6 == 0x00 {
            let is_unsigned = op3 == 5;
            let (fbits, is_f64) = if is_d {
                (self.machine.cpu[0].qregs[rn][0], true)
            } else {
                (self.machine.cpu[0].qregs[rn][0] as u32 as u64, false)
            };
            let val: u64 = if is_f64 {
                let r = f64::from_bits(fbits).round();
                match (is_unsigned, sf) {
                    (false, true) => r as i64 as u64,
                    (false, false) => r as i32 as i64 as u64,
                    (true, true) => r as u64,
                    (true, false) => r as u32 as u64,
                }
            } else {
                let r = f32::from_bits(fbits as u32).round();
                match (is_unsigned, sf) {
                    (false, true) => r as i64 as u64,
                    (false, false) => r as i32 as i64 as u64,
                    (true, true) => r as u64,
                    (true, false) => r as u32 as u64,
                }
            };
            self.write_gp_xzr(rd, val, sf);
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
            // NOTE (Build #4): the fixed-point FCVTZS/ZU form lives
            // in the rmode==3 class (typ 0/2, scale != 0) and is
            // handled by the arm before the `is_d` match above — it
            // is NOT here. rmode==1/2 with sub6 != 0 is unallocated.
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
            self.write_gp_xzr(rd, val, sf);
            self.advance_pc(pc);
            return Some(Ok(()));
        }
        if rmode != 0 {
            return None;
        }

        // SCVTF / UCVTF: op3==2/3, b11_10==0, sub6==0x00.
        if b11_10 == 0 && sub6 == 0x00 && (op3 == 2 || op3 == 3) {
            let src = self.read_gp_xzr(rn, sf);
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
                self.write_gp_xzr(rd, if is_d { v } else { v as u32 as u64 }, is_d);
            } else {
                // GP -> FP.
                let v = self.read_gp_xzr(rn, is_d);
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
        // FSQRT / FRINT* (T782 Step 1c build #4): rmode==0, b11_10==0,
        // (op3, sub6) = FSQRT (1, 0x30), FRINTN (4, 0x10), FRINTP
        // (4, 0x30), FRINTM (5, 0x10), FRINTZ (5, 0x30), FRINTA
        // (6, 0x10), FRINTI (6, 0x30), FRINTX (7, 0x10). (7, 0x30)
        // is unallocated and declines. FRINTX/FRINTI round to
        // nearest, ties to even (FPCR is not modelled; the default
        // RN rounding mode is used). Sweep words: 0x1e61c000
        // (fsqrt d0, d0), 0x1e65c009 (frintz d9, d0), 0x1e674000
        // (frintx d0, d0).
        if b11_10 == 0 && ((op3 == 1 && sub6 == 0x30) || (op3 >= 4 && op3 <= 7)) {
            let mode = match (op3, sub6) {
                (1, 0x30) => 0u8, // FSQRT
                (4, 0x10) => 1,   // FRINTN
                (4, 0x30) => 2,   // FRINTP
                (5, 0x10) => 3,   // FRINTM
                (5, 0x30) => 4,   // FRINTZ
                (6, 0x10) => 5,   // FRINTA
                (6, 0x30) => 6,   // FRINTI
                (7, 0x10) => 7,   // FRINTX
                _ => return None,
            };
            let v = self.machine.cpu[0].qregs[rn][0];
            let r: u64 = if is_d {
                let f = f64::from_bits(v);
                let out = match mode {
                    0 => f.sqrt(),
                    1 => f.round_ties_even(),
                    2 => f.ceil(),
                    3 => f.floor(),
                    4 => f.trunc(),
                    5 => f.round(),
                    6 | 7 => f.round_ties_even(),
                    _ => unreachable!(),
                };
                out.to_bits()
            } else {
                let f = f32::from_bits(v as u32);
                let out = match mode {
                    0 => f.sqrt(),
                    1 => f.round_ties_even(),
                    2 => f.ceil(),
                    3 => f.floor(),
                    4 => f.trunc(),
                    5 => f.round(),
                    6 | 7 => f.round_ties_even(),
                    _ => unreachable!(),
                };
                out.to_bits() as u64
            };
            self.set_q64(rd, r);
            self.advance_pc(pc);
            return Some(Ok(()));
        }
        None
    }

    // T782 Build 16: FABD (scalar) — Rd = |Rn - Rm|.
    // Exact mask: top byte 0x7E, bit21 == 1, type bits[23:22]
    // 10 = S / 11 = D, opcode bits[15:10] == 110101 (6-bit
    // opcode; bits[11:10] are 01 — see u1 decode_fabd_scalar).
    // Assembler-verified: fabd s0,s0,s1 = 0x7ea1d400
    // (the halt word), fabd d0,d0,d1 = 0x7ee1d400; no H form
    // (assembler rejects fabd h). S/D read the low 64 bits of
    // qregs and write via set_q64, exactly like the FP 2-source
    // arm in fp_scalar. NaN propagates (|NaN| is NaN); a -0.0
    // difference becomes +0.0 via abs().
    fn fp_fabd_scalar(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        if (word >> 24) != 0x7E || ((word >> 21) & 1) != 1 {
            return None;
        }
        let type_bits = (word >> 22) & 0x3;
        let is_d = match type_bits {
            0b10 => false,
            0b11 => true,
            _ => return None,
        };
        if ((word >> 10) & 0x3F) != 0b110101 {
            return None;
        }
        let rn = ((word >> 5) & 0x1F) as usize;
        let rm = ((word >> 16) & 0x1F) as usize;
        let rd = (word & 0x1F) as usize;
        let a_lo = self.machine.cpu[0].qregs[rn][0];
        let b_lo = self.machine.cpu[0].qregs[rm][0];
        if is_d {
            let r = (f64::from_bits(a_lo) - f64::from_bits(b_lo)).abs();
            self.set_q64(rd, r.to_bits());
        } else {
            let r = (f32::from_bits(a_lo as u32) - f32::from_bits(b_lo as u32)).abs();
            self.set_q64(rd, r.to_bits() as u64);
        }
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // FP 3-source (T782 Step 1c build #4): FMADD/FMSUB/FNMADD/FNMSUB
    // (top byte 0x1F: bits[31:29]==000, bits[28:24]==11111). The
    // type is bits[23:22] (0=S, 1=D); o1 (bit21) negates the
    // product, o3 (bit15) subtracts the addend. The four mnemonics
    // collapse to one fused multiply-add: result = sa.mul_add(b, sc)
    // where sa = -a if o1 else a, sc = -c if o3 else c (FMADD:
    // a*b+c, FMSUB: a*b-c, FNMADD: c-a*b, FNMSUB: -(a*b+c)). The
    // fused multiply-add is used (single rounding). Sweep words:
    // 0x1f420c20 (fmadd d0, d1, d2, d3), 0x1f020c20 (fmadd s0, s1,
    // s2, s3), 0x1f428c20 (fmsub d0, d1, d2, d3).
    fn fp_scalar_3src(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        if (word & 0xFF00_0000) != 0x1F00_0000 {
            return None;
        }
        let typ = (word >> 22) & 0x3;
        let is_d = match typ {
            0 => false,
            1 => true,
            _ => return None, // 2=H (FP16), 3=unallocated
        };
        let o1 = (word >> 21) & 1 == 1;
        let rm = ((word >> 16) & 0x1F) as usize;
        let o3 = (word >> 15) & 1 == 1;
        let ra = ((word >> 10) & 0x1F) as usize;
        let rn = ((word >> 5) & 0x1F) as usize;
        let rd = (word & 0x1F) as usize;
        if is_d {
            let a = f64::from_bits(self.machine.cpu[0].qregs[rn][0]);
            let b = f64::from_bits(self.machine.cpu[0].qregs[rm][0]);
            let c = f64::from_bits(self.machine.cpu[0].qregs[ra][0]);
            // ARM (T792 group d; old code negated a on o1 and c
            // on o3, inverting three of four): FMADD (o1,o3)=
            // (0,0): a*b+c; FMSUB (0,1): c-a*b; FNMADD (1,0):
            // -a*b-c; FNMSUB (1,1): a*b-c. So the product is
            // negated iff o1!=o3 and the addend iff o1.
            let sa = if o1 != o3 { -a } else { a };
            let sc = if o1 { -c } else { c };
            self.set_q64(rd, sa.mul_add(b, sc).to_bits());
        } else {
            let a = f32::from_bits(self.machine.cpu[0].qregs[rn][0] as u32);
            let b = f32::from_bits(self.machine.cpu[0].qregs[rm][0] as u32);
            let c = f32::from_bits(self.machine.cpu[0].qregs[ra][0] as u32);
            let sa = if o1 != o3 { -a } else { a };
            let sc = if o1 { -c } else { c };
            self.set_q64(rd, sa.mul_add(b, sc).to_bits() as u64);
        }
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // Scalar by-element FMUL/FMLA/FMLS (T782 Step 1c build #4;
    // FMLA/FMLS added T792 group g, fused via mul_add): top byte
    // 0x5F (U==0), opcodes 9/1/5. The scalar-shift class shares
    // 0x5F/0x7F and declines here (SHL-scalar stays a trap). CORRECTED
    // 2026-12-01: the element size is bits[23:22] (2=S, 3=D) — Q
    // is always 1 in this class, not the size bit. The indexed
    // source register Rm is 5 bits: M (bit20) is the high bit
    // (assembler-verified: v20.d[0] = 0x4fd49020). Index: D = H
    // (bit11, L must be 0); S = (L<<1)|H. Sweep word: 0x5fc29000
    // (fmul d0, d0, v2.d[0]).
    fn fp_scalar_byelem(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        let top = (word >> 24) & 0xFF;
        if top != 0x5F && top != 0x7F {
            return None;
        }
        let u = (word >> 29) & 1 == 1;
        let size = (word >> 22) & 0x3;
        let b21 = (word >> 21) & 1 == 1;
        let opcode = (word >> 12) & 0xF;
        let b10 = (word >> 10) & 1 == 1;
        if u || b10 || (opcode != 9 && opcode != 1 && opcode != 5) {
            return None;
        }
        let is_d = match size {
            3 => true,
            2 => false,
            _ => return None, // 0/1 are the integer/H by-element forms
        };
        let l = b21 as usize;
        let m = ((word >> 20) & 1) as usize;
        let rm = (m << 4) | (((word >> 16) & 0xF) as usize);
        let h = ((word >> 11) & 1) as usize;
        let rn = ((word >> 5) & 0x1F) as usize;
        let rd = (word & 0x1F) as usize;
        if is_d && l != 0 {
            return None; // D index is H only; L must be 0
        }
        let idx = if is_d { h } else { (h << 1) | l }; // T782 B17: S index is (H<<1)|L, not (L<<1)|H
        let esz: u32 = if is_d { 64 } else { 32 };
        let b = lane(self.q128(rm), esz, idx);
        if is_d {
            let a = f64::from_bits(self.machine.cpu[0].qregs[rn][0]);
            let y = f64::from_bits(b);
            let old = f64::from_bits(self.machine.cpu[0].qregs[rd][0]);
            let out = match opcode {
                9 => a * y,
                1 => a.mul_add(y, old),
                _ => (-a).mul_add(y, old),
            };
            self.set_q64(rd, out.to_bits());
        } else {
            let a = f32::from_bits(self.machine.cpu[0].qregs[rn][0] as u32);
            let y = f32::from_bits(b as u32);
            let old = f32::from_bits(self.machine.cpu[0].qregs[rd][0] as u32);
            let out = match opcode {
                9 => a * y,
                1 => a.mul_add(y, old),
                _ => (-a).mul_add(y, old),
            };
            self.set_q64(rd, out.to_bits() as u64);
        }
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // Scalar shift by immediate (T782 B17): top bytes 0x5F/0x7F, D
    // form only (esz==64, immh in 8..=15). SHL (U=0, opc5=0x0A):
    // shift = imm - 64 (0..=63). USHR (U=1, opc5=0x00): shift =
    // 128 - imm (1..=64). The scalar-shift class shares 0x5F/0x7F
    // with scalar by-element; fp_scalar_byelem declines it (opcode
    // != 9), and this fn declines by-element words (opcode 9).
    // No collision with scalar by-element: the only U=1/opc5=0x00
    // by-element form would be scalar MLA, which the assembler
    // rejects (scalar by-element is FP-only: FMUL/FMLA/FMLS).
    // Assembler-verified: shl d2,d0,#32 = 0x5f605402,
    // ushr d2,d0,#1 = 0x7f7f0402.
    fn fp_scalar_shift(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        let top = (word >> 24) & 0xFF;
        if top != 0x5F && top != 0x7F {
            return None;
        }
        let u = (word >> 29) & 1;
        let immh = (word >> 19) & 0xF;
        let immb = (word >> 16) & 0x7;
        let opc5 = (word >> 11) & 0x1F;
        if immh < 8 {
            return None; // D form only: esz==64 needs immh in 8..=15
        }
        let imm = ((immh << 3) | immb) as i32;
        let shift = match (u, opc5) {
            (0, 0x0A) => {
                let s = imm - 64;
                if s < 0 || s > 63 {
                    return None;
                }
                s as u32
            }
            (1, 0x00) => {
                let s = 128 - imm;
                if s < 1 || s > 64 {
                    return None;
                }
                s as u32
            }
            _ => return None,
        };
        let rn = ((word >> 5) & 0x1F) as usize;
        let rd = (word & 0x1F) as usize;
        let v = self.machine.cpu[0].qregs[rn][0];
        let out: u64 = if u == 0 {
            v << shift
        } else if shift == 64 {
            0
        } else {
            v >> shift
        };
        self.set_q64(rd, out);
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // Scalar FCVT from FP16 (T782 B17): top byte 0x1E, type
    // bits[23:22]==3 (H source), opcode bits[20:15]==0b000100
    // (FCVT), sub6 bits[15:10]==0x10 (S dest) / 0x30 (D dest).
    // The 0x1E gate in fp_simd_exec excludes bit23==1, so H-source
    // words never reach fp_scalar today — this narrow carve-out
    // is called after fp_scalar with its own top-byte gate. The
    // H value is read via f16_bits_to_f32 from the low 16 bits of
    // the source register (exact, including subnormals); the
    // result is written with set_q64 (upper bits zeroed).
    // Assembler-verified: fcvt s2,h1 = 0x1ee24022,
    // fcvt d2,h1 = 0x1ee2c022.
    fn fp_scalar_fcvt_h(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        if (word >> 24) != 0x1E {
            return None;
        }
        if (word >> 22) & 0x3 != 0b11 {
            return None; // bits[23:22]==3 (H source) only
        }
        // The 6-bit opcode overlaps the dest-size bit: bit15 is
        // 0 for an S dest and 1 for a D dest, so H->S is 0b000100
        // and H->D is 0b000101 (bits[20:16] == 0b00010 in both).
        let opcode = (word >> 15) & 0x3F;
        if opcode != 0b000100 && opcode != 0b000101 {
            return None; // FCVT only (H-form FRINT/FSQRT/FABS are unallocated)
        }
        let sub6 = (word >> 10) & 0x3F;
        let is_d = match sub6 {
            0x10 => false, // FCVT S <- H
            0x30 => true,  // FCVT D <- H
            _ => return None,
        };
        let rn = ((word >> 5) & 0x1F) as usize;
        let rd = (word & 0x1F) as usize;
        let h = (self.machine.cpu[0].qregs[rn][0] & 0xFFFF) as u16;
        let f = f16_bits_to_f32(h);
        if is_d {
            self.set_q64(rd, (f as f64).to_bits());
        } else {
            self.set_q64(rd, f.to_bits() as u64);
        }
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // Vector by-element (T782 B17): the 0x0F class (bits[28:24]==
    // 01111), b10==0. Opcode is bits[15:12]; U selects the integer
    // / FP halves: FMUL (U0, 9), FMLA (U0, 1), MUL (U0, 8), MLA
    // (U1, 0), UMLAL (U1, 2), UMULL (U1, 10), SQDMULH (U0, 12),
    // SQRDMULH (U0, 13). CORRECTED 2026-12-02: the element index
    // is UInt(H:L:M) with H the MSB — S = (H<<1)|L, H index =
    // (H<<2)|(L<<1)|M, D index = H (L must be 0). The old code had
    // S=(L<<1)|H (s[1] and s[2] swapped); it never fired because
    // every verified word used index 0. H-size (size 1): Rm is
    // bits[19:16] ONLY (bit20 is the M index bit; the assembler
    // rejects v16+ here). S/D (size 2/3): Rm is 5 bits
    // (bits[20:16]). Integer MUL/MLA are 16/32-bit only (size 3
    // is unallocated — the assembler rejects .2d); long UMLAL/
    // UMULL are size 2 only, dest always .2d, Q selects the Vn
    // half. SQDMULH/SQRDMULH are 16/32-bit only. Sweep words:
    // 0x4fc29020 (fmul v0.2d, v1.2d, v2.d[0]), 0x0f829020
    // (fmul v0.2s).
    fn fp_byelem(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        if (word & 0x8000_0000) != 0 || (word >> 24) & 0x1F != 0x0F {
            return None;
        }
        let q = (word >> 30) & 1 == 1;
        let u = (word >> 29) & 1 == 1;
        let size = (word >> 22) & 0x3;
        let l = (word >> 21) & 1 == 1;
        let m = ((word >> 20) & 1) as usize;
        let opcode = (word >> 12) & 0xF;
        let h = ((word >> 11) & 1) as usize;
        let b10 = (word >> 10) & 1 == 1;
        if b10 {
            return None;
        }
        // op: 0=FMUL, 1=FMLA, 2=MUL, 3=MLA, 4=UMLAL, 5=UMULL,
        // 6=SQDMULH, 7=SQRDMULH, 8=FMLS (T792 group g).
        let op = match (u, opcode) {
            (false, 9) => 0u8,  // FMUL
            (false, 1) => 1,   // FMLA
            (false, 5) => 8,   // FMLS
            (false, 8) => 2,   // MUL
            (true, 0) => 3,    // MLA
            (true, 2) => 4,    // UMLAL
            (true, 10) => 5,   // UMULL
            (false, 12) => 6,  // SQDMULH
            (false, 13) => 7,  // SQRDMULH
            _ => return None,
        };
        let is_fp = op <= 1 || op == 8;
        let is_long = op == 4 || op == 5;
        // Element size + index + Rm. Long ops: size 2 only.
        // H (size 1): Rm is bits[19:16], idx=(H<<2)|(L<<1)|M.
        // S/D (size 2/3): Rm is 5 bits, idx=(H<<1)|L / H.
        let (rm, idx, esz): (usize, usize, u32) = if is_long {
            if size != 2 {
                return None;
            }
            (((word >> 16) & 0x1F) as usize, (h << 1) | (l as usize), 32)
        } else if size == 1 {
            (((word >> 16) & 0xF) as usize, (h << 2) | ((l as usize) << 1) | m, 16)
        } else if size == 2 {
            (((word >> 16) & 0x1F) as usize, (h << 1) | (l as usize), 32)
        } else if size == 3 && is_fp {
            if l {
                return None; // D index is H only; L must be 0
            }
            (((word >> 16) & 0x1F) as usize, h, 64)
        } else {
            return None; // size 0, or size 3 integer (assembler rejects .2d)
        };
        if size == 3 && !q {
            return None; // .1d has no valid vector form
        }
        let rn = ((word >> 5) & 0x1F) as usize;
        let rd = (word & 0x1F) as usize;
        if is_long {
            // UMLAL/UMULL: dest is always .2d; Q selects the Vn
            // half (Q=0 low, Q=1 high). The element is S (32-bit).
            let vn = self.q128(rn);
            let half: u128 = if q { vn >> 64 } else { vn & 0xFFFF_FFFF_FFFF_FFFF };
            let b = lane(self.q128(rm), 32, idx);
            let old = self.q128(rd);
            let mut res: u128 = 0;
            for i in 0..2 {
                let av = lane(half, 32, i);
                let prod = av as u64 * b as u64;
                let out = if op == 4 { lane(old, 64, i).wrapping_add(prod) } else { prod };
                res = set_lane(res, 64, i, out);
            }
            self.set_q128(rd, res);
            self.advance_pc(pc);
            return Some(Ok(()));
        }
        let datasize = if q { 128 } else { 64 };
        let dmask: u128 = if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFF };
        let nlanes = datasize / esz as usize;
        let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
        let a = self.q128(rn) & dmask;
        let b = lane(self.q128(rm), esz, idx);
        let old = self.q128(rd) & dmask;
        let mut res: u128 = 0;
        for i in 0..nlanes {
            if is_fp {
                if esz == 64 {
                    let x = f64::from_bits(lane(a, 64, i));
                    let y = f64::from_bits(b);
                    let o = f64::from_bits(lane(old, 64, i));
                    let out = match op {
                        0 => x * y,
                        1 => x.mul_add(y, o), // FMLA fused (T792 g)
                        _ => (-x).mul_add(y, o), // FMLS fused
                    };
                    res = set_lane(res, 64, i, out.to_bits());
                } else {
                    let x = f32::from_bits(lane(a, 32, i) as u32);
                    let y = f32::from_bits(b as u32);
                    let o = f32::from_bits(lane(old, 32, i) as u32);
                    let out = match op {
                        0 => x * y,
                        1 => x.mul_add(y, o), // FMLA fused (T792 g)
                        _ => (-x).mul_add(y, o), // FMLS fused
                    };
                    res = set_lane(res, 32, i, out.to_bits() as u64);
                }
            } else {
                let av = lane(a, esz, i);
                let out: u64 = match op {
                    2 => av.wrapping_mul(b) & lmask, // MUL
                    3 => lane(old, esz, i).wrapping_add(av.wrapping_mul(b)) & lmask, // MLA
                    _ => {
                        // SQDMULH / SQRDMULH: p*2 (+ rounding),
                        // >>esz, saturate to the signed esz range.
                        let p = sext(av, esz) as i128 * sext(b, esz) as i128;
                        let mut d = p * 2;
                        if op == 7 {
                            d += 1i128 << (esz - 1);
                        }
                        let r = d >> esz;
                        let lo = -(1i128 << (esz - 1));
                        let hi = (1i128 << (esz - 1)) - 1;
                        (r.clamp(lo, hi) as u64) & lmask
                    }
                };
                res = set_lane(res, esz, i, out);
            }
        }
        if q {
            self.set_q128(rd, res);
        } else {
            self.set_q64(rd, res as u64);
        }
        self.advance_pc(pc);
        Some(Ok(()))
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
            self.write_gp_xzr(rd, val, q);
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
            self.write_gp_xzr(rd, val, q);
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // ADD (vector): U=0, bit21=1, opc5=0x10, bit10=1. Per-lane
        // wrapping add, no flags. (SUB is U=1, claimed at L2413.)
        // esz==64 with Q==0 declines (.1d is UNDEFINED for
        // 3-reg-same; sweep item S3, Build 13 guard fix).
        if u == 0 && b21 == 1 && opc5 == 0x10 && b10 == 1 {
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

        // SHADD (T782 Step 1c build #4): U=0, bit21=1, opc5==0x00,
        // bit10=1. Signed halving add: per lane, (a + b) >> 1 with
        // the sum computed in i128 (no overflow) and the shift
        // arithmetic. The DUP-element arm is (u==0, b21==0, opc5==
        // 0x00, b10==1), so bit21 distinguishes it. Sweep word:
        // 0x4e610441 (shadd v1.2d, v2.2d, v1.2d, libm).
        if u == 0 && b21 == 1 && opc5 == 0x00 && b10 == 1 {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let sum = sext(lane(a, esz, i), esz) as i128
                    + sext(lane(b, esz, i), esz) as i128;
                let out = (sum >> 1) as u64;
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
        // CNT exists only with size==0 (8-bit elements); size 1/2
        // words are architecturally UNDEFINED (objdump prints
        // `.inst ... ; undefined`), so they decline instead of
        // mis-executing (sweep item S2, Build 13 guard fix).
        if u == 0 && b21 == 1 && opc5 == 0x0B && b10 == 0 && rm == 0 {
            if size != 0 {
                return None;
            }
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
        // opc5==0x09 (the old comment here claimed 0x0C — wrong;
        // 0x0C is SUBHN, probed by the sweep); SQXTUN has U=1,
        // opc5==0x05. SHLL has opc5==0x07.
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

        // SQXTN / UQXTN / SQXTUN (T782 Step 1c build #13, sweep
        // item 5): bit21=1, opc5==0x09 (SQXTN U=0, UQXTN U=1) or
        // opc5==0x05 (SQXTUN U=1), bit10=0, bits[20:16]==0b00001.
        // Saturating narrow, same shape as XTN above: each source
        // lane (2x dest width) saturates to the dest range — SQXTN
        // signed source to signed dest, UQXTN unsigned source to
        // unsigned dest, SQXTUN signed source to unsigned dest
        // (negative saturates to 0). Q=0 writes the low 64 bits
        // (upper zeroed), Q=1 writes the high 64 bits (low half
        // preserved). Sweep probe words: 0x0e214800 (sqxtn v0.8b,
        // v0.8h), 0x4e214800 (sqxtn2 v0.16b, v0.8h), 0x2e212800
        // (sqxtun v0.8b, v0.8h).
        if ((word >> 31) & 1) == 0
            && b21 == 1
            && b10 == 0
            && rm == 0b00001
            && ((u == 0 && opc5 == 0x09)
                || (u == 1 && opc5 == 0x09)
                || (u == 1 && opc5 == 0x05))
        {
            let src_esz = match size {
                0 => 16u32,
                1 => 32,
                2 => 64,
                _ => return None,
            };
            let dst_esz = src_esz / 2;
            let src = self.q128(rn);
            let nlanes = 128 / src_esz as usize;
            let dmask2: u64 = if dst_esz == 32 {
                u64::MAX
            } else {
                (1u64 << dst_esz) - 1
            };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = lane(src, src_esz, i);
                let out: u64 = if u == 0 && opc5 == 0x09 {
                    // SQXTN: signed source, signed dest range.
                    let sv = sext(v, src_esz);
                    let lo = -(1i64 << (dst_esz - 1));
                    let hi = (1i64 << (dst_esz - 1)) - 1;
                    (sv.clamp(lo, hi) as u64) & dmask2
                } else if u == 1 && opc5 == 0x09 {
                    // UQXTN: unsigned source, unsigned dest range.
                    let hi = if dst_esz == 32 {
                        u32::MAX as u64
                    } else {
                        (1u64 << dst_esz) - 1
                    };
                    v.min(hi) & dmask2
                } else {
                    // SQXTUN: signed source, unsigned dest range.
                    let sv = sext(v, src_esz);
                    let hi = if dst_esz == 32 {
                        u32::MAX as i64
                    } else {
                        (1i64 << dst_esz) - 1
                    };
                    (sv.clamp(0, hi) as u64) & dmask2
                };
                res = set_lane(res, dst_esz, i, out);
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
        // Build #4: ORN (U=0,size=3) = a | !b. The write masks to
        // datasize (set_q64 for Q=0), so the NOT above datasize is
        // discarded. Sweep word 0x4e20c020 etc. (libm).
        if b21 == 1 && opc5 == 0x03 && b10 == 1 {
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let res: u128 = match (u, size) {
                (0, 0) => a & b,
                (0, 1) => a & !b,
                (0, 2) => a | b,
                (0, 3) => a | !b,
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
        // esz==64 with Q==0 declines (.1d is UNDEFINED for
        // 3-reg-same; sweep item S4, Build 13 guard fix).
        if u == 1 && b21 == 1 && b10 == 1 && (opc5 == 0x11 || opc5 == 0x07 || opc5 == 0x14 || opc5 == 0x15)
        {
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

        // CMLE (zero, T782 Step 1c build #13): U=1, bit21=1,
        // opc5=0x13, bit10=0, bits[20:16]==0. Signed compare less
        // than or equal to zero: per lane, Rd = all-ones if
        // (signed) Vn <= 0 else 0 (the U=1 twin of the CMEQ arm
        // above; the U=0 opc5==0x15 twin is the existing CMLT
        // arm). Assembler-verified: cmle v0.4s, v0.4s, #0 =
        // 0x6ea09800. esz==64 with Q==0 declines (.1d invalid).
        if u == 1 && b21 == 1 && opc5 == 0x13 && b10 == 0 && rm == 0 {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let hit = sext(lane(a, esz, i), esz) <= 0;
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

        // CMGE (zero, T782 Step 1c build #4; CORRECTED build #13,
        // expert #60 / DDI 0487 C7.2.26): U=1, bit21=1, opc5=0x11,
        // bit10=0, bits[20:16]==0. The zero compare is SIGNED:
        // per lane, Rd = all-ones if (signed) Vn >= 0 else 0. The
        // Build #4 draft read it as an unsigned compare ("unsigned
        // >= 0 is always true, so every lane is all-ones"), which
        // is wrong for CMGE #0 — a negative lane is NOT >= 0. The
        // old all-ones body is replaced by the signed per-lane
        // compare below. Sweep word 0x2e208800 (cmge v0.8b, v0.8b,
        // #0, libart). Assembler-verified: cmge v0.4s, v0.4s, #0
        // = 0x6ea08800.
        if u == 1 && b21 == 1 && opc5 == 0x11 && b10 == 0 && rm == 0 {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let hit = sext(lane(a, esz, i), esz) >= 0;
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

        // CMGT (zero, T782 Step 1c build #13): U=0, bit21=1,
        // opc5=0x11, bit10=0, bits[20:16]==0. Signed compare
        // greater than zero: per lane, Rd = all-ones if (signed)
        // Vn > 0 else 0 (the signed twin of the corrected CMGE
        // arm above; the U=1 opc5==0x13 twin is CMLE below).
        // Assembler-verified: cmgt v0.4s, v0.4s, #0 = 0x4ea08800.
        // esz==64 with Q==0 declines (.1d invalid).
        if u == 0 && b21 == 1 && opc5 == 0x11 && b10 == 0 && rm == 0 {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let hit = sext(lane(a, esz, i), esz) > 0;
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

        // TRN1 / TRN2 (T782 Step 1c build #4; lane parity fixed in
        // Build 6): U=0, bit21=0, opc5==0x05 (TRN1) / 0x0D (TRN2),
        // bit10=0. ARM ARM (AdvSIMD TRN): TRN1 takes the even lanes
        // of BOTH Vn and Vm; TRN2 takes the odd lanes of both. XTN has
        // bit21==1, so it does not collide; UZP/ZIP use opc5
        // 0x03/0x0B/0x07/0x0F. Sweep words 0x4ecf29c9 (trn1 v9.2d),
        // 0x4e416820 (trn2 v0.8h).
        if u == 0 && b21 == 0 && b10 == 0 && (opc5 == 0x05 || opc5 == 0x0D) {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes / 2 {
                let (x, y) = if opc5 == 0x05 {
                    // TRN1: even of Vn, even of Vm.
                    (lane(a, esz, i * 2), lane(b, esz, i * 2))
                } else {
                    // TRN2: odd of Vn, odd of Vm.
                    (lane(a, esz, i * 2 + 1), lane(b, esz, i * 2 + 1))
                };
                res = set_lane(res, esz, i * 2, x);
                res = set_lane(res, esz, i * 2 + 1, y);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // CMGT / CMGE (register, T782 Step 1c build #13,
        // build7-queue 03-cmgt.md + 07-cmge-saddl.md): U=0,
        // bit21=1, opc5=0x06 (CMGT) / 0x07 (CMGE), bit10=1.
        // Signed per-lane compare: Rd = all-ones if Rn > Rm
        // (CMGT) or Rn >= Rm (CMGE), else 0. The signed twins of
        // the CMHI (U=1, opc5=0x06) and CMHS (U=1, opc5=0x07)
        // arms. The live wall word 0x4ee33400 is CMGT v0.2d,
        // v0.2d, v3.2d (Step 4 forward run b12, halt step
        // 4,422,906,558). Assembler-verified: cmgt v1.16b,
        // v5.16b, v0.16b = 0x4e2034a1, cmge v0.4s, v2.4s, v0.4s
        // = 0x4ea03c40. esz==64 with Q==0 (.1d) has no valid
        // form (assembler rejects it) and declines, as CMHI.
        if u == 0 && b21 == 1 && (opc5 == 0x06 || opc5 == 0x07) && b10 == 1 {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let hit = if opc5 == 0x06 {
                    sext(lane(a, esz, i), esz) > sext(lane(b, esz, i), esz)
                } else {
                    sext(lane(a, esz, i), esz) >= sext(lane(b, esz, i), esz)
                };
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
        // Build #4: SMAX is the U=0 twin (per-lane SIGNED maximum,
        // via sext); the guard drops the U pin and branches inside.
        // Sweep words 0x4e60c040 etc. (libm).
        if b21 == 1 && opc5 == 0x0C && b10 == 1 {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let out = if u == 1 {
                    lane(a, esz, i).max(lane(b, esz, i))
                } else {
                    sext(lane(a, esz, i), esz).max(sext(lane(b, esz, i), esz)) as u64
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

        // UMIN (T782 Step 1c build #3): U=1, bit21=1, opc5=0x0D,
        // bit10=1. Per-lane unsigned minimum. UADALP is the same
        // opc5 with bit10==0, Rm==0, so it does not collide. Sweep
        // words 0x6ea46c01 etc. (linker64). esz==64 with Q==0
        // declines (.1d invalid).
        // Build #4: SMIN is the U=0 twin (per-lane SIGNED minimum,
        // via sext); the guard drops the U pin and branches inside.
        if b21 == 1 && opc5 == 0x0D && b10 == 1 {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let out = if u == 1 {
                    lane(a, esz, i).min(lane(b, esz, i))
                } else {
                    sext(lane(a, esz, i), esz).min(sext(lane(b, esz, i), esz)) as u64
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

        // ABS (vector, T782 Step 1c build #13, sweep item 5): U=0,
        // bit21=1, opc5=0x17, bit10=0, bits[20:16]==0. Per-lane
        // absolute value; the most negative value maps to itself
        // (wraps, same as two's-complement NEG of INT_MIN). NEG is
        // the U=1 twin of this key. Sweep word 0x4ea0b800 (abs
        // v0.4s, v0.4s). esz==64 with Q==0 declines (.1d invalid).
        if u == 0 && b21 == 1 && opc5 == 0x17 && b10 == 0 && rm == 0 {
            if size == 3 && !q {
                return None;
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = sext(lane(a, esz, i), esz);
                let out = (v.wrapping_abs() as u64) & lmask;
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

        // RBIT (T782 Step 1c build #4): U=1, bit21=1, opc5=0x0B,
        // bit10=0, bits[20:16]==0, size==1. Reverses the 8 bits of
        // each byte (only .8b/.16b are valid — the assembler rejects
        // .4h/.2d, so the size field is fixed at 01 and is part of
        // the opcode). MVN is the same key with size==0. Sweep
        // words 0x6e605861 (rbit v1.16b, v3.16b), 0x6e605846
        // (rbit v6.16b, v2.16b, libcrypto).
        if u == 1 && b21 == 1 && opc5 == 0x0B && b10 == 0 && rm == 0 && size == 1 {
            let src = self.q128(rn) & dmask;
            let mut res: u128 = 0;
            for i in 0..datasize / 8 {
                let b = lane(src, 8, i) as u8;
                res = set_lane(res, 8, i, b.reverse_bits() as u64);
            }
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

        // REV16 (T782 Step 1c build #13, build7-queue
        // 08-rev16-clz-cmhi.md): U=0, bit21=1, opc5=0x03,
        // bit10=0, bits[20:16]==0, size==0. Reverses the bytes
        // within each 16-bit halfword: each 16-bit unit has its
        // two bytes swapped. Only the .8b/.16b forms exist
        // (size==0); REV32 (U=1, opc5=0x01) and REV64 (U=0,
        // opc5=0x01) are the neighbouring arms. Sweep word:
        // 0x0e201800 (rev16 v0.8b, v0.8b, libicuuc).
        if u == 0 && b21 == 1 && opc5 == 0x03 && b10 == 0 && rm == 0 && size == 0 {
            let src = self.q128(rn) & dmask;
            let mut res: u128 = 0;
            for i in 0..datasize / 16 {
                let h = lane(src, 16, i) as u16;
                res = set_lane(res, 16, i, h.swap_bytes() as u64);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // CLZ (vector, T782 Step 1c build #13, build7-queue
        // 08-rev16-clz-cmhi.md): U=1, bit21=1, opc5=0x09,
        // bit10=0, bits[20:16]==0. Per-lane count-leading-zeros:
        // each lane is replaced by the number of leading zero
        // bits in that lane (an all-zero lane counts esize). The
        // U=0 twin is CLS and stays unclaimed; size==3 has no
        // valid form (the assembler rejects .1d/.2d) and declines.
        // Sweep words: 0x2ea04801 (clz v1.2s, v0.2s), 0x6ea04801
        // (clz v1.4s, v0.4s, libart-compiler).
        if u == 1 && b21 == 1 && opc5 == 0x09 && b10 == 0 && rm == 0 {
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
                let c = v.leading_zeros() - (64 - esz);
                res = set_lane(res, esz, i, c as u64);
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

        // SADDL / SADDL2 (T782 Step 1c build #13, build7-queue
        // 07-cmge-saddl.md): U=0, bit21=1, opc5=0x00, bit10=0.
        // Signed add long: BOTH sources are narrow (size 0/1/2 =
        // 8/16/32; size==3 has no valid form), each lane is
        // sign-extended to the wide size and added; Q selects the
        // low (Q=0) or high (Q=1, SADDL2) narrow half of both
        // sources and the destination is ALWAYS the full 128-bit
        // Vd (set_q128). The sum of two sign-extended narrow lanes
        // always fits the wide lane, so the saturating helper is
        // a no-op here — it is shared with SADDW below, where the
        // wide + narrow sum CAN overflow. Sweep words: 0x0ea00043
        // (saddl v3.2d, v2.2s, v0.2s) etc. (libandroid_runtime
        // SkRegion translate).
        if u == 0 && b21 == 1 && opc5 == 0x00 && b10 == 0 {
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
            let half_n: u128 = if q { vn >> 64 } else { vn & 0xFFFF_FFFF_FFFF_FFFF };
            let half_m: u128 = if q { vm >> 64 } else { vm & 0xFFFF_FFFF_FFFF_FFFF };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let out = sat_add_wide(
                    sext(lane(half_n, nesz, i), nesz),
                    sext(lane(half_m, nesz, i), nesz),
                    wesz,
                );
                res = set_lane(res, wesz, i, out);
            }
            self.set_q128(rd, res);
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // SADDW / SADDW2 (T782 Step 1c build #13, build7-queue
        // 07-cmge-saddl.md): U=0, bit21=1, opc5=0x02, bit10=0.
        // Signed add wide: the destination is ALWAYS
        // the full 128-bit Vd (set_q128); Vn is wide (wesz lanes)
        // and the narrow source is the LOW half (Q=0, SADDW) or
        // HIGH half (Q=1, SADDW2) of Vm at the narrow esize,
        // sign-extended and added WRAPPING at the wide width
        // (T792 group f: ARM SADDW does not saturate; the old
        // saturating helper is only a no-op for SADDL).
        // size 0/1/2 = narrow 8/16/32; size==3 has no valid
        // form. Sweep word: 0x4ea01021 (saddw2 v1.2d, v1.2d,
        // v0.4s, libandroid_runtime SkRegion translate).
        if u == 0 && b21 == 1 && opc5 == 0x02 && b10 == 0 {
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
                let out = (sext(lane(vn, wesz, i), wesz) as i128
                    + sext(lane(half, nesz, i), nesz) as i128)
                    as u64
                    & dmask2;
                res = set_lane(res, wesz, i, out);
            }
            self.set_q128(rd, res);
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

        // Widening three-different (T782 Step 1c build #4): bit21=1,
        // bit10=0, opc5==0x04 (SUBL), 0x10 (MLAL), 0x18 (MULL).
        // U=0 is the signed form (SMLAL/SMULL/SSUBL), U=1 the
        // unsigned form (UMLAL/UMULL/USUBL). size 0/1/2 = narrow
        // 8/16/32 (size==3 has no valid form). Q selects the LOW
        // (Q=0) or HIGH (Q=1) narrow half of both sources; the
        // destination is ALWAYS the full 128-bit Vd (set_q128).
        // MULL: a*b (exact in i128/u128, low wesz bits kept).
        // MLAL: old dest lane + a*b (wrapping). SUBL: widen(a) -
        // widen(b). This is the Step 4 wall family: the live trap
        // word 0x2e638022 is UMLAL v2.4s, v1.4h, v3.4h in linker64
        // __dl__calculate_gnu_hash_neon. Sweep words: 0x2e628020
        // (umlal v0.4s), 0x6e628020 (umlal2 v0.4s), 0x2e62c020
        // (umull v0.4s), 0x2ea28020 (umlal v0.2d), 0x2e222020
        // (usubl v0.8h).
        if b21 == 1 && b10 == 0 && (opc5 == 0x04 || opc5 == 0x10 || opc5 == 0x18) {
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
            let half_n: u128 = if q { vn >> 64 } else { vn & 0xFFFF_FFFF_FFFF_FFFF };
            let half_m: u128 = if q { vm >> 64 } else { vm & 0xFFFF_FFFF_FFFF_FFFF };
            let old = self.q128(rd);
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let a = lane(half_n, nesz, i);
                let b = lane(half_m, nesz, i);
                let out: u64 = if u == 1 {
                    match opc5 {
                        0x18 => (a as u128 * b as u128) as u64,
                        0x10 => lane(old, wesz, i)
                            .wrapping_add((a as u128 * b as u128) as u64),
                        _ => a.wrapping_sub(b),
                    }
                } else {
                    let sa = sext(a, nesz) as i128;
                    let sb = sext(b, nesz) as i128;
                    match opc5 {
                        0x18 => (sa * sb) as u64,
                        0x10 => lane(old, wesz, i).wrapping_add((sa * sb) as u64),
                        _ => (sa - sb) as u64,
                    }
                };
                res = set_lane(res, wesz, i, out);
            }
            self.set_q128(rd, res);
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // FRINT (vector, two-reg-misc, T782 B17): U, opc5==0x11/0x13,
        // b10==0, Rm==1. Modes from (U, bit23, opc5-bit12): N=(0,0,0),
        // P=(0,1,0), M=(0,0,1), Z=(0,1,1), A=(1,0,0), X=(1,0,1),
        // I=(1,1,1); (1,1,0) is unallocated. esz = bit22 (0=S, 1=D);
        // .1d (size==3, Q==0) is undefined. Assembler-verified wall
        // word: frintm v2.2s, v2.2s = 0x0e219842 (faulting PC
        // 0x7D533DB624 at step 15,967,114,035). Rounding: N/X/I use
        // round_ties_even (Rust), P=ceil, M=floor, Z=trunc, A=round
        // (half away from zero).
        if b21 == 1 && b10 == 0 && rm == 1 && (opc5 == 0x11 || opc5 == 0x13) {
            if size & 1 == 1 && !q {
                return None; // .1d undefined
            }
            let bit23 = (word >> 23) & 1;
            let bit12 = (opc5 >> 1) & 1;
            let mode: u8 = match (u, bit23, bit12) {
                (0, 0, 0) => 0, // FRINTN
                (0, 1, 0) => 1, // FRINTP
                (0, 0, 1) => 2, // FRINTM
                (0, 1, 1) => 3, // FRINTZ
                (1, 0, 0) => 4, // FRINTA
                (1, 0, 1) => 5, // FRINTX
                (1, 1, 1) => 5, // FRINTI (same rounding as FRINTX)
                _ => return None, // (1, 1, 0) unallocated
            };
            let esz: u32 = if size & 1 == 1 { 64 } else { 32 };
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                if esz == 64 {
                    let f = f64::from_bits(lane(a, 64, i));
                    let out = match mode {
                        0 | 5 => f.round_ties_even(),
                        1 => f.ceil(),
                        2 => f.floor(),
                        3 => f.trunc(),
                        _ => f.round(),
                    };
                    res = set_lane(res, 64, i, out.to_bits());
                } else {
                    let f = f32::from_bits(lane(a, 32, i) as u32);
                    let out = match mode {
                        0 | 5 => f.round_ties_even(),
                        1 => f.ceil(),
                        2 => f.floor(),
                        3 => f.trunc(),
                        _ => f.round(),
                    };
                    res = set_lane(res, 32, i, out.to_bits() as u64);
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

        // FSQRT (vector, two-reg-misc, T782 B17): U=1, opc5==0x1F,
        // b10==0, Rm==1, size 2/3 (S/D only). .1d (size==3, Q==0)
        // is undefined. Rust sqrt matches IEEE sqrt exactly.
        if u == 1 && b21 == 1 && opc5 == 0x1F && b10 == 0 && rm == 1 && (size == 2 || size == 3) {
            if size == 3 && !q {
                return None; // .1d undefined
            }
            let esz: u32 = if size == 3 { 64 } else { 32 };
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                if esz == 64 {
                    let f = f64::from_bits(lane(a, 64, i));
                    res = set_lane(res, 64, i, f.sqrt().to_bits());
                } else {
                    let f = f32::from_bits(lane(a, 32, i) as u32);
                    res = set_lane(res, 32, i, f.sqrt().to_bits() as u64);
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

        // FRECPE (vector, two-reg-misc, T782 B17): U=0, opc5==0x1B,
        // b10==0, Rm==1, size 2/3 (S/D only). The architectural
        // result is a reciprocal ESTIMATE (Newton-Raphson seed); we
        // return the exact 1.0/x, which is a valid (more accurate)
        // seed for the guest's refinement loop. .1d undefined.
        if u == 0 && b21 == 1 && opc5 == 0x1B && b10 == 0 && rm == 1 && (size == 2 || size == 3) {
            if size == 3 && !q {
                return None; // .1d undefined
            }
            let esz: u32 = if size == 3 { 64 } else { 32 };
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                if esz == 64 {
                    let f = f64::from_bits(lane(a, 64, i));
                    res = set_lane(res, 64, i, (1.0f64 / f).to_bits());
                } else {
                    let f = f32::from_bits(lane(a, 32, i) as u32);
                    res = set_lane(res, 32, i, (1.0f32 / f).to_bits() as u64);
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

        // FCVTNU / FCVTNS (vector, two-reg-misc, T782 B17): U=1/U=0,
        // opc5==0x15, b10==0, Rm==1, size 0/1 (S/D source; the dest
        // is a 32/64-bit integer lane). Round-to-nearest-even, then
        // a saturating Rust `as` cast (NaN -> 0, out-of-range ->
        // min/max), matching ARM FCVTN[US]. .1d (size==1, Q==0)
        // is undefined. FCVTNS is the U=0 twin (0 queue words) as
        // family completion.
        if b21 == 1 && opc5 == 0x15 && b10 == 0 && rm == 1 && size <= 1 {
            if size == 1 && !q {
                return None; // .1d undefined
            }
            let esz: u32 = if size == 1 { 64 } else { 32 };
            let unsigned = u == 1;
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                if esz == 64 {
                    let f = f64::from_bits(lane(a, 64, i));
                    let r = f.round_ties_even();
                    let out: u64 = if unsigned { r as u64 } else { r as i64 as u64 };
                    res = set_lane(res, 64, i, out);
                } else {
                    let f = f32::from_bits(lane(a, 32, i) as u32);
                    let r = f.round_ties_even();
                    let out: u64 = if unsigned { r as u32 as u64 } else { r as i32 as u64 };
                    res = set_lane(res, 32, i, out);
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

        // Halving add/sub (T782 B17): SHADD is the existing
        // (U=0, 0x00, b10=1) arm; the rest of the family lives
        // here. UHADD (1,0x00), SRHADD (0,0x02), URHADD (1,0x02),
        // SHSUB (0,0x04), UHSUB (1,0x04), all b21=1, b10=1.
        // Signed ops sign-extend; unsigned ops zero-extend.
        // UHSUB uses i128 signed arithmetic ((a-b)>>1, then mask)
        // so 0-1 gives 255 (wrapping_sub + logical shift would
        // give 127). Rounding variants add 1 before shifting.
        if b21 == 1
            && b10 == 1
            && ((u == 0 && (opc5 == 0x02 || opc5 == 0x04))
                || (u == 1 && (opc5 == 0x00 || opc5 == 0x02 || opc5 == 0x04)))
        {
            if size == 3 && !q {
                return None; // .1d undefined
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            // op: 0=UHADD, 1=URHADD, 2=UHSUB, 3=SRHADD, 4=SHSUB.
            let op = match (u, opc5) {
                (1, 0x00) => 0u8,
                (1, 0x02) => 1,
                (1, 0x04) => 2,
                (0, 0x02) => 3,
                (0, 0x04) => 4,
                _ => return None,
            };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let av = lane(a, esz, i);
                let bv = lane(b, esz, i);
                let out: u64 = match op {
                    0 => (((av as u128 + bv as u128) >> 1) as u64) & lmask,
                    1 => (((av as u128 + bv as u128 + 1) >> 1) as u64) & lmask,
                    2 => (((av as i128 - bv as i128) >> 1) as u64) & lmask,
                    3 => (((sext(av, esz) as i128 + sext(bv, esz) as i128 + 1) >> 1) as u64)
                        & lmask,
                    _ => (((sext(av, esz) as i128 - sext(bv, esz) as i128) >> 1) as u64)
                        & lmask,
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

        // Saturating add/sub (T782 B17): SQADD (0,0x01), SQSUB
        // (0,0x05), UQADD (1,0x01), all b21=1, b10=1. Signed ops
        // clamp in i128; UQADD clamps to (1<<esz)-1.
        if b21 == 1 && b10 == 1 && ((u == 0 && (opc5 == 0x01 || opc5 == 0x05)) || (u == 1 && opc5 == 0x01)) {
            if size == 3 && !q {
                return None; // .1d undefined
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            // op: 0=SQADD, 1=SQSUB, 2=UQADD.
            let op = match (u, opc5) {
                (0, 0x01) => 0u8,
                (0, 0x05) => 1,
                (1, 0x01) => 2,
                _ => return None,
            };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let av = lane(a, esz, i);
                let bv = lane(b, esz, i);
                let out: u64 = match op {
                    0 => {
                        let s = sext(av, esz) as i128 + sext(bv, esz) as i128;
                        let lo = -(1i128 << (esz - 1));
                        let hi = (1i128 << (esz - 1)) - 1;
                        (s.clamp(lo, hi) as u64) & lmask
                    }
                    1 => {
                        let d = sext(av, esz) as i128 - sext(bv, esz) as i128;
                        let lo = -(1i128 << (esz - 1));
                        let hi = (1i128 << (esz - 1)) - 1;
                        (d.clamp(lo, hi) as u64) & lmask
                    }
                    _ => {
                        let s = av as u128 + bv as u128;
                        let hi = (1u128 << esz) - 1;
                        (s.min(hi) as u64) & lmask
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

        // Absolute difference / accumulate (T782 B17): SABD
        // (0,0x0E), UABD (1,0x0E), SABA (0,0x0F), all b21=1,
        // b10=1. SABD takes |sext(a)-sext(b)|; SABA adds that
        // difference (wrapping) into the old dest lane.
        if b21 == 1 && b10 == 1 && ((u == 0 && (opc5 == 0x0E || opc5 == 0x0F)) || (u == 1 && opc5 == 0x0E)) {
            if size == 3 && !q {
                return None; // .1d undefined
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let old = self.q128(rd) & dmask;
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            // op: 0=SABD, 1=UABD, 2=SABA.
            let op = match (u, opc5) {
                (0, 0x0E) => 0u8,
                (1, 0x0E) => 1,
                (0, 0x0F) => 2,
                _ => return None,
            };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let av = lane(a, esz, i);
                let bv = lane(b, esz, i);
                let diff: u64 = match op {
                    0 => (sext(av, esz) as i128 - sext(bv, esz) as i128).unsigned_abs() as u64
                        & lmask,
                    1 => av.max(bv) - av.min(bv),
                    _ => lane(old, esz, i)
                        .wrapping_add(
                            (sext(av, esz) as i128 - sext(bv, esz) as i128).unsigned_abs()
                                as u64,
                        )
                        & lmask,
                };
                res = set_lane(res, esz, i, diff);
            }
            if q {
                self.set_q128(rd, res);
            } else {
                self.set_q64(rd, res as u64);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // SSHL (T782 B17): U=0, opc5==0x08, b21=1, b10=1 — the
        // signed twin of the existing USHL (U=1) arm. The shift
        // count is the low byte of the Vm lane as a SIGNED value:
        // >=0 shifts left (count>=esz -> 0), <0 shifts right
        // arithmetically (count magnitude>=esz -> all sign bits).
        if u == 0 && b21 == 1 && opc5 == 0x08 && b10 == 1 {
            if size == 3 && !q {
                return None; // .1d undefined
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let av = lane(a, esz, i);
                let shift = (lane(b, esz, i) as u8) as i8 as i64;
                let out: u64 = if shift >= 0 {
                    let m = shift as u64;
                    if m >= esz as u64 {
                        0
                    } else {
                        (av << m) & lmask
                    }
                } else {
                    let m = shift.unsigned_abs();
                    if m >= esz as u64 {
                        if sext(av, esz) < 0 { lmask } else { 0 }
                    } else {
                        (sext(av, esz) >> m) as u64 & lmask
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

        // SQDMULH / SQRDMULH (three-same, T782 B17): (0,0x16) /
        // (1,0x16), b21=1, b10=1, 16/32-bit only (size 1/2; size
        // 0/3 -> None). p = sext(a)*sext(b) in i128, doubled; the
        // rounding form adds 1<<(esz-1); >>esz (arithmetic), then
        // saturate to the signed esz range.
        if b21 == 1 && b10 == 1 && opc5 == 0x16 {
            if size == 0 || size == 3 {
                return None; // 16/32-bit only
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            let round = u == 1;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let p = sext(lane(a, esz, i), esz) as i128 * sext(lane(b, esz, i), esz) as i128;
                let mut d = p * 2;
                if round {
                    d += 1i128 << (esz - 1);
                }
                let r = d >> esz;
                let lo = -(1i128 << (esz - 1));
                let hi = (1i128 << (esz - 1)) - 1;
                let out = (r.clamp(lo, hi) as u64) & lmask;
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

        // MLS (T782 B17): U=1, opc5==0x12, b21=1, b10=1 — the
        // subtract twin of MLA (U=1, 0x10): Rd = old - a*b,
        // wrapping at the element size.
        if u == 1 && b21 == 1 && opc5 == 0x12 && b10 == 1 {
            if size == 3 && !q {
                return None; // .1d undefined
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let old = self.q128(rd) & dmask;
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let out = lane(old, esz, i)
                    .wrapping_sub(lane(a, esz, i).wrapping_mul(lane(b, esz, i)))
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

        // SMAXP / SMINP (T782 B17): U=0, opc5==0x14/0x15, b21=1,
        // b10=1 — the signed twins of UMAXP/UMINP. Pairwise: the
        // first half of the result comes from Vn pairs, the second
        // half from Vm pairs; comparisons are signed.
        if u == 0 && b21 == 1 && b10 == 1 && (opc5 == 0x14 || opc5 == 0x15) {
            if size == 3 && !q {
                return None; // .1d undefined
            }
            let esz = esize_of(size);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let is_max = opc5 == 0x14;
            let elements = nlanes / 2;
            let mut res: u128 = 0;
            for i in 0..elements {
                let x = lane(a, esz, i * 2);
                let y = lane(a, esz, i * 2 + 1);
                let out = if if is_max {
                    sext(x, esz) >= sext(y, esz)
                } else {
                    sext(x, esz) <= sext(y, esz)
                } {
                    x
                } else {
                    y
                };
                res = set_lane(res, esz, i, out);
            }
            for i in 0..elements {
                let x = lane(b, esz, i * 2);
                let y = lane(b, esz, i * 2 + 1);
                let out = if if is_max {
                    sext(x, esz) >= sext(y, esz)
                } else {
                    sext(x, esz) <= sext(y, esz)
                } {
                    x
                } else {
                    y
                };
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

        // ADDHN / RADDHN / SUBHN / RSUBHN (T782 B17): (U=0/1,
        // opc5==0x08/0x0C), b21=1, b10==0, size<=2. Narrowing:
        // sources are full 128-bit at 2*esz, the dest lane is
        // esz bits (the high half of the 2*esz sum/difference);
        // Q selects the DEST half (Q=0 low, Q=1 high, low
        // preserved). R variants add 1<<(esz-1) before shifting.
        // i128 arithmetic + arithmetic shift + mask reproduces
        // ARM exactly, including negative results (e.g. 0-0x100
        // rounds to 0xFF at 8-bit).
        if b21 == 1 && b10 == 0 && ((u == 0 && (opc5 == 0x08 || opc5 == 0x0C)) || (u == 1 && (opc5 == 0x08 || opc5 == 0x0C))) {
            if size == 3 {
                return None;
            }
            let desz = esize_of(size);
            let sesz = desz * 2;
            let nlanes = 128 / sesz as usize;
            let vn = self.q128(rn);
            let vm = self.q128(rm);
            // op: 0=ADDHN, 1=RADDHN, 2=SUBHN, 3=RSUBHN.
            let op = match (u, opc5) {
                (0, 0x08) => 0u8,
                (1, 0x08) => 1,
                (0, 0x0C) => 2,
                (1, 0x0C) => 3,
                _ => return None,
            };
            let round: i128 = if op == 1 || op == 3 { 1i128 << (desz - 1) } else { 0 };
            let mut narrow: u64 = 0;
            for i in 0..nlanes {
                let av = lane(vn, sesz, i) as i128;
                let bv = lane(vm, sesz, i) as i128;
                let v: i128 = match op {
                    0 | 1 => av + bv + round,
                    _ => av - bv + round,
                };
                let out = ((v >> desz) as u64) & ((1u64 << desz) - 1);
                narrow = set_lane(narrow as u128, desz, i, out) as u64;
            }
            if q {
                let lo = self.machine.cpu[0].qregs[rd][0];
                self.set_q128(rd, lo as u128 | ((narrow as u128) << 64));
            } else {
                self.set_q64(rd, narrow);
            }
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // UADDL / UADDL2 (T782 B17): U=1, opc5==0x00, b21=1,
        // b10==0 — the unsigned twin of the existing SADDL arm.
        // Widening: narrow esz is 8/16/32 (size<=2); Q selects
        // the SOURCE half; the dest is always the full 128-bit Vd.
        if u == 1 && b21 == 1 && opc5 == 0x00 && b10 == 0 {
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
            let half_n: u128 = if q { vn >> 64 } else { vn & 0xFFFF_FFFF_FFFF_FFFF };
            let half_m: u128 = if q { vm >> 64 } else { vm & 0xFFFF_FFFF_FFFF_FFFF };
            let dmask2: u64 = if wesz == 64 { u64::MAX } else { (1u64 << wesz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let out = lane(half_n, nesz, i).wrapping_add(lane(half_m, nesz, i)) & dmask2;
                res = set_lane(res, wesz, i, out);
            }
            self.set_q128(rd, res);
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // SMLSL / UMLSL (T782 B17): opc5==0x14, b21=1, b10==0 —
        // the subtract twins of the long MULL/MLAL arm (opc5
        // 0x04/0x10/0x18): Rd = old - widen(a)*widen(b), exact in
        // i128/u128, low wesz bits kept. U=0 signed, U=1 unsigned.
        if b21 == 1 && b10 == 0 && opc5 == 0x14 {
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
            let half_n: u128 = if q { vn >> 64 } else { vn & 0xFFFF_FFFF_FFFF_FFFF };
            let half_m: u128 = if q { vm >> 64 } else { vm & 0xFFFF_FFFF_FFFF_FFFF };
            let old = self.q128(rd);
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let prod: u64 = if u == 1 {
                    (lane(half_n, nesz, i) as u128 * lane(half_m, nesz, i) as u128) as u64
                } else {
                    (sext(lane(half_n, nesz, i), nesz) as i128
                        * sext(lane(half_m, nesz, i), nesz) as i128) as u64
                };
                let out = lane(old, wesz, i).wrapping_sub(prod);
                res = set_lane(res, wesz, i, out);
            }
            self.set_q128(rd, res);
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // SSUBW / USUBW (T782 B17): opc5==0x06, b21=1, b10==0 —
        // the subtract twins of SADDW/UADDW: Rd = widen(Vn) -
        // widen(Vm-half). Both WRAP at the wide width (T792
        // group f: ARM SSUBW does not saturate).
        if b21 == 1 && opc5 == 0x06 && b10 == 0 {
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
                let out: u64 = if u == 1 {
                    lane(vn, wesz, i).wrapping_sub(lane(half, nesz, i)) & dmask2
                } else {
                    (sext(lane(vn, wesz, i), wesz) as i128
                        - sext(lane(half, nesz, i), nesz) as i128)
                        as u64
                        & dmask2
                };
                res = set_lane(res, wesz, i, out);
            }
            self.set_q128(rd, res);
            self.advance_pc(pc);
            return Some(Ok(()));
        }

        // Vector FP three-same (T782 Step 1c build #4). CORRECTED
        // 2026-12-01: all seven forms have bit10==1 (the earlier
        // b10==0 table was wrong — the assembler proves it: fmul
        // v0.2d = 0x6e62dc20 has bit10==1, and UCVTF is the b10==0
        // twin with Rm==1). The FP element size is bit22 ONLY
        // (0=S, 1=D); bit23 is an opcode bit: FADD (bit23=0) vs
        // FSUB (bit23=1), FMAXNM (0) vs FMINNM (1). FADD (U=0,
        // opc5=0x1A), FSUB (0, 0x1A, bit23=1), FMUL (U=1, 0x1B),
        // FDIV (1, 0x1F), FMAXNM (0, 0x18), FMINNM (0, 0x18,
        // bit23=1), FADDP-vector (1, 0x1A). FMAXNM/FMINNM/FADDP
        // have 0 residual words but are included as same-arm family
        // completion (assembler-verified). FADDP-vector mirrors
        // UMAXP/UMINP: the first half comes from Vn pairs, the
        // second half from Vm pairs. The guard is the exact key, so
        // a non-match falls through to the later arms (UCVTF needs
        // b10==0 and is never swallowed here). Sweep words:
        // 0x4e62d420 (fadd v0.2d), 0x6e62dc20 (fmul v0.2d),
        // 0x6e62fc20 (fdiv v0.2d), 0x4e62c420 (fmaxnm v0.2d).
        if b21 == 1
            && b10 == 1
            && ((u == 0
                && (opc5 == 0x1A
                    || opc5 == 0x18
                    || opc5 == 0x1E
                    || opc5 == 0x19
                    || opc5 == 0x1F))
                || (u == 1 && (opc5 == 0x1A || opc5 == 0x1B || opc5 == 0x1F)))
        {
            let bit23 = (word >> 23) & 1 == 1;
            let op = match (u, opc5, bit23) {
                (0, 0x1A, false) => 0u8, // FADD
                (0, 0x1A, true) => 1,    // FSUB
                (1, 0x1B, false) => 2,    // FMUL
                (1, 0x1F, false) => 3,    // FDIV
                (0, 0x18, false) => 4,    // FMAXNM
                (0, 0x18, true) => 5,     // FMINNM
                (1, 0x1A, false) => 6,    // FADDP-vector
                (1, 0x1A, true) => 7,     // FABD (bit23=1)
                (0, 0x1E, false) => 8,    // FMAX
                (0, 0x1E, true) => 9,     // FMIN
                (0, 0x19, false) => 10,   // FMLA
                (0, 0x19, true) => 11,    // FMLS
                (0, 0x1F, false) => 12,   // FRECPS
                _ => return None, // (U=0, 0x1F, bit23=1) unallocated; bit23==1 with U==1 is unallocated
            };
            let esz: u32 = if size & 1 == 1 { 64 } else { 32 };
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let mut res: u128 = 0;
            let old = self.q128(rd) & dmask;
            if op == 6 {
                // FADDP-vector: pairwise over BOTH sources.
                let elements = nlanes / 2;
                for i in 0..elements {
                    let (x, y) = if esz == 64 {
                        (
                            f64::from_bits(lane(a, 64, i * 2)),
                            f64::from_bits(lane(a, 64, i * 2 + 1)),
                        )
                    } else {
                        (
                            f32::from_bits(lane(a, 32, i * 2) as u32) as f64,
                            f32::from_bits(lane(a, 32, i * 2 + 1) as u32) as f64,
                        )
                    };
                    let out = x + y;
                    if esz == 64 {
                        res = set_lane(res, 64, i, out.to_bits());
                    } else {
                        res = set_lane(res, 32, i, (out as f32).to_bits() as u64);
                    }
                }
                for i in 0..elements {
                    let (x, y) = if esz == 64 {
                        (
                            f64::from_bits(lane(b, 64, i * 2)),
                            f64::from_bits(lane(b, 64, i * 2 + 1)),
                        )
                    } else {
                        (
                            f32::from_bits(lane(b, 32, i * 2) as u32) as f64,
                            f32::from_bits(lane(b, 32, i * 2 + 1) as u32) as f64,
                        )
                    };
                    let out = x + y;
                    if esz == 64 {
                        res = set_lane(res, 64, elements + i, out.to_bits());
                    } else {
                        res = set_lane(res, 32, elements + i, (out as f32).to_bits() as u64);
                    }
                }
            } else {
                for i in 0..nlanes {
                    if esz == 64 {
                        let x = f64::from_bits(lane(a, 64, i));
                        let y = f64::from_bits(lane(b, 64, i));
                        let out = match op {
                            0 => x + y,
                            1 => x - y,
                            2 => x * y,
                            3 => x / y,
                            4 => x.max(y), // FMAXNM: Rust max ignores a single NaN.
                            5 => x.min(y), // FMINNM: same.
                            7 => (x - y).abs(), // FABD
                            8 => {
                                // FMAX: propagate a canonical NaN (mirror fp_scalar).
                                if x.is_nan() || y.is_nan() { f64::NAN } else { x.max(y) }
                            }
                            9 => {
                                // FMIN: propagate a canonical NaN.
                                if x.is_nan() || y.is_nan() { f64::NAN } else { x.min(y) }
                            }
                            10 => x.mul_add(y, f64::from_bits(lane(old, 64, i))), // FMLA fused (T792 g)
                            11 => (-x).mul_add(y, f64::from_bits(lane(old, 64, i))), // FMLS fused
                            12 => (-x).mul_add(y, 2.0), // FRECPS fused
                            _ => unreachable!(),
                        };
                        res = set_lane(res, 64, i, out.to_bits());
                    } else {
                        let x = f32::from_bits(lane(a, 32, i) as u32);
                        let y = f32::from_bits(lane(b, 32, i) as u32);
                        let out = match op {
                            0 => x + y,
                            1 => x - y,
                            2 => x * y,
                            3 => x / y,
                            4 => x.max(y),
                            5 => x.min(y),
                            7 => (x - y).abs(), // FABD
                            8 => {
                                // FMAX: propagate a canonical NaN (mirror fp_scalar).
                                if x.is_nan() || y.is_nan() { f32::NAN } else { x.max(y) }
                            }
                            9 => {
                                // FMIN: propagate a canonical NaN.
                                if x.is_nan() || y.is_nan() { f32::NAN } else { x.min(y) }
                            }
                            10 => x.mul_add(y, f32::from_bits(lane(old, 32, i) as u32)), // FMLA fused (T792 g)
                            11 => (-x).mul_add(y, f32::from_bits(lane(old, 32, i) as u32)), // FMLS fused
                            12 => (-x).mul_add(y, 2.0), // FRECPS fused
                            _ => unreachable!(),
                        };
                        res = set_lane(res, 32, i, out.to_bits() as u64);
                    }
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

        // FCMGT / FCMGE / FCMEQ (register, T782 Step 1c build #13,
        // build7-queue 05-fcmgt-fcmeq.md): bit21=1, opc5==0x1C,
        // bit10=1. The FP element size is bit22 ONLY (0=S, 1=D);
        // bit23 is an opcode bit, as for FADD/FSUB: FCMGT is
        // (U=1, bit23=1), FCMGE is (U=1, bit23=0), FCMEQ is
        // (U=0, bit23=0). (U=0, bit23=1) is FACGT and stays
        // unclaimed. Per-lane FP compare with the usual
        // NaN-quiet semantics: a NaN lane compares false (Rust
        // `>` / `>=` / `==` already do this; -0.0 == +0.0).
        // Assembler-verified: fcmgt v1.4s, v1.4s, v2.4s =
        // 0x6ea2e421, fcmge v0.4s, v0.4s, v0.4s = 0x6e20e400,
        // fcmeq v2.4s, v2.4s, v0.4s = 0x4e20e442. FCMGE-register
        // is family completion in the same arm (0 queue words).
        if b21 == 1 && opc5 == 0x1C && b10 == 1 {
            let op: u8 = match (u, size) {
                (1, 2) | (1, 3) => 0, // FCMGT: a > b
                (1, 0) | (1, 1) => 1, // FCMGE: a >= b
                (0, 0) | (0, 1) => 2, // FCMEQ: a == b
                _ => return None,     // (U=0, size 2/3): FACGT
            };
            let esz: u32 = if size & 1 == 1 { 64 } else { 32 };
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let b = self.q128(rm) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let hit = if esz == 64 {
                    let x = f64::from_bits(lane(a, 64, i));
                    let y = f64::from_bits(lane(b, 64, i));
                    match op {
                        0 => x > y,
                        1 => x >= y,
                        _ => x == y,
                    }
                } else {
                    let x = f32::from_bits(lane(a, 32, i) as u32);
                    let y = f32::from_bits(lane(b, 32, i) as u32);
                    match op {
                        0 => x > y,
                        1 => x >= y,
                        _ => x == y,
                    }
                };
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

        // FCMGT / FCMGE / FCMEQ / FCMLE / FCMLT (zero, T782 Step 1c
        // build #13, build7-queue 05-fcmgt-fcmeq.md): bit21=1,
        // bit10=0, bits[20:16]==0, size==2/3 (bit23==1 is part of
        // the opcode; bit22 selects S/D). Compare each lane against
        // +0.0; a NaN lane compares false. The queue word is FCMEQ
        // #0.0 (0x4ea0d842, fcmeq v2.4s, v2.4s, #0.0); the other
        // four are the same-arm family completion. Assembler-
        // verified: fcmgt #0.0 = 0x4ea0c800 (U=0, opc5=0x19),
        // fcmge #0.0 = 0x6ea0c800 (U=1, opc5=0x19), fcmeq #0.0
        // = 0x4ea0d842 (U=0, opc5=0x1B), fcmle #0.0 = 0x6ea0d800
        // (U=1, opc5=0x1B), fcmlt #0.0 = 0x4ea0e800 (U=0,
        // opc5=0x1D). (U=1, opc5=0x1D) is unallocated and declines.
        if b21 == 1 && (opc5 == 0x19 || opc5 == 0x1B || opc5 == 0x1D) && b10 == 0 && rm == 0
        {
            let op: u8 = match (u, opc5) {
                (0, 0x19) => 0, // FCMGT #0: a > 0
                (1, 0x19) => 1, // FCMGE #0: a >= 0
                (0, 0x1B) => 2, // FCMEQ #0: a == 0
                (1, 0x1B) => 3, // FCMLE #0: a <= 0
                (0, 0x1D) => 4, // FCMLT #0: a < 0
                _ => return None,
            };
            if size != 2 && size != 3 {
                return None;
            }
            let esz: u32 = if size == 3 { 64 } else { 32 };
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let hit = if esz == 64 {
                    let x = f64::from_bits(lane(a, 64, i));
                    match op {
                        0 => x > 0.0,
                        1 => x >= 0.0,
                        2 => x == 0.0,
                        3 => x <= 0.0,
                        _ => x < 0.0,
                    }
                } else {
                    let x = f32::from_bits(lane(a, 32, i) as u32);
                    match op {
                        0 => x > 0.0,
                        1 => x >= 0.0,
                        2 => x == 0.0,
                        3 => x <= 0.0,
                        _ => x < 0.0,
                    }
                };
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

        // FNEG / FABS (vector, T782 Step 1c build #4): bit21=1,
        // opc5==0x1F, bit10=0, bits[20:16]==0, size==2/3 (bit23==1
        // — this is what separates them from FDIV, which has
        // size==0/1). U=1 is FNEG, U=0 is FABS. Sweep words:
        // 0x6ee0f821 (fneg v1.2d), 0x4ee0f821 (fabs v1.2d).
        if b21 == 1 && opc5 == 0x1F && b10 == 0 && rm == 0 && (size == 2 || size == 3) {
            let esz: u32 = if size == 3 { 64 } else { 32 };
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = lane(a, esz, i);
                let out = if u == 1 {
                    // FNEG: flip the sign bit.
                    v ^ (1u64 << (esz - 1))
                } else {
                    // FABS: clear the sign bit.
                    v & !(1u64 << (esz - 1))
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

        // UCVTF / SCVTF (vector, T782 Step 1c build #4): bit21=1,
        // opc5==0x1B, bit10=0, bits[20:16]==1, size==0/1 (bit22
        // selects S/D). U=1 is UCVTF (unsigned source), U=0 is
        // SCVTF (signed source). The scalar twin is fp_scalar_cvt
        // (0x1E class); this is the vector form. Sweep words:
        // 0x6e61d8a5 (ucvtf v5.2d), 0x4e61d820 (scvtf v0.2d).
        if b21 == 1 && opc5 == 0x1B && b10 == 0 && rm == 1 && size <= 1 {
            let esz: u32 = if size == 1 { 64 } else { 32 };
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = lane(a, esz, i);
                if esz == 64 {
                    let out = if u == 1 {
                        (v as f64).to_bits()
                    } else {
                        (v as i64 as f64).to_bits()
                    };
                    res = set_lane(res, 64, i, out);
                } else {
                    let out = if u == 1 {
                        (v as u32 as f32).to_bits() as u64
                    } else {
                        (v as u32 as i32 as f32).to_bits() as u64
                    };
                    res = set_lane(res, 32, i, out);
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

        // FCVTZS / FCVTZU (vector, T782 Step 1c build #13,
        // build7-queue 04-fcvt-vector.md): bit21=1, opc5==0x17,
        // bit10=0, bits[20:16]==1, size==2 (S) / 3 (D). Per-lane
        // FP-to-integer, truncate toward zero, saturating at the
        // destination width, NaN -> 0 (Rust `as` does exactly
        // this, as in the scalar FCVTZS arm). U=0 is FCVTZS
        // (signed), U=1 is FCVTZU (unsigned). The size==0/1 (H)
        // forms need FP16 and decline. ADDV (Rm==17) and NEG
        // (Rm==0) share opc5/b10 but differ in Rm, so they do
        // not collide. Assembler-verified: fcvtzs v0.2s, v0.2s
        // = 0x0ea1b800, fcvtzs v0.4s, v2.4s = 0x4ea1b840,
        // fcvtzu v0.2d, v0.2d = 0x6ee1b800.
        if b21 == 1 && opc5 == 0x17 && b10 == 0 && rm == 1 {
            if size != 2 && size != 3 {
                return None;
            }
            let esz: u32 = if size == 3 { 64 } else { 32 };
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & dmask;
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let out: u64 = if esz == 64 {
                    let f = f64::from_bits(lane(a, 64, i));
                    if u == 1 {
                        f as u64
                    } else {
                        f as i64 as u64
                    }
                } else {
                    let f = f32::from_bits(lane(a, 32, i) as u32);
                    if u == 1 {
                        f as u32 as u64
                    } else {
                        f as i32 as u64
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

        // FCVTN / FCVTL (vector, T782 Step 1c build #13,
        // build7-queue 04-fcvt-vector.md): U=0, bit21=1,
        // opc5==0x0D (FCVTN) / 0x0F (FCVTL), bit10=0,
        // bits[20:16]==1, size==0/1. FCVTN narrows (round to
        // nearest, ties to even): size==0 is S->H, size==1 is
        // D->S; the source is the full 128-bit Vn and the result
        // lands in the low half (Q=0, upper zeroed) or the high
        // half (Q=1, FCVTN2, low half preserved). FCVTL widens
        // (exact): size==0 is H->S, size==1 is S->D; the source
        // is the low half (Q=0) or high half (Q=1, FCVTL2) of Vn
        // and the destination is always the full 128-bit Vd.
        // Assembler-verified: fcvtn v1.2s, v1.2d = 0x0e616821,
        // fcvtn2 v2.4s, v0.2d = 0x4e616802, fcvtl v4.2d, v0.2s
        // = 0x0e617804, fcvtl2 v0.2d, v0.4s = 0x4e617800.
        if u == 0 && b21 == 1 && (opc5 == 0x0D || opc5 == 0x0F) && b10 == 0 && rm == 1 {
            if size > 1 {
                return None;
            }
            if opc5 == 0x0D {
                // FCVTN / FCVTN2.
                let src_esz: u32 = if size == 1 { 64 } else { 32 };
                let dst_esz = src_esz / 2;
                let nlanes = 128 / src_esz as usize;
                let src = self.q128(rn);
                let mut res: u128 = if q { self.q128(rd) } else { 0 };
                let base = if q { nlanes } else { 0 };
                for i in 0..nlanes {
                    let out: u64 = if src_esz == 64 {
                        let f = f64::from_bits(lane(src, 64, i));
                        // Plain `as` narrows with round-to-nearest,
                        // ties to even; do NOT round to integer
                        // first (round_ties_even is FRINTN, not
                        // FCVTN — 1.5f64 must stay 1.5f32).
                        (f as f32).to_bits() as u64
                    } else {
                        let f = f32::from_bits(lane(src, 32, i) as u32);
                        f32_to_f16_bits(f) as u64
                    };
                    res = set_lane(res, dst_esz, base + i, out);
                }
                if q {
                    self.set_q128(rd, res);
                } else {
                    self.set_q64(rd, res as u64);
                }
            } else {
                // FCVTL / FCVTL2.
                let src_esz: u32 = if size == 1 { 32 } else { 16 };
                let dst_esz = src_esz * 2;
                let nlanes = 128 / dst_esz as usize;
                let src = self.q128(rn);
                let half: u128 = if q { src >> 64 } else { src & 0xFFFF_FFFF_FFFF_FFFF };
                let mut res: u128 = 0;
                for i in 0..nlanes {
                    let out: u64 = if src_esz == 32 {
                        let f = f32::from_bits(lane(half, 32, i) as u32);
                        (f as f64).to_bits()
                    } else {
                        let f = f16_bits_to_f32(lane(half, 16, i) as u16);
                        f.to_bits() as u64
                    };
                    res = set_lane(res, dst_esz, i, out);
                }
                self.set_q128(rd, res);
            }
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
        // Xd takes the full 64 bits (XZR for Rn==31, T792). Sweep words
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
            let val = self.read_gp_xzr(rn, false) & ((1u64 << esz) - 1);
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
        // zero-extend via read_gp; Xd takes the full 64 bits (XZR
        // for Rn==31, T792). Sweep words 0x4e181d82 (mov v2.d[1], x12)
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
            let val = self.read_gp_xzr(rn, esz == 64);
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

        // PMULL (T782 Step 1c build #7): U=0, bit21=1, opc5=0x1C,
        // bit10=0, size==0, Q==0. Carryless polynomial multiply,
        // 8-bit form only: each destination halfword is the GF(2)
        // product of the corresponding source bytes (low 64 bits of
        // Vn and Vm). The result is always the full 128-bit vector
        // (vD.8h), so set_q128 unconditionally — Q does not select
        // the width here. The 64-bit forms (size==3, FEAT_PMULL)
        // and PMULL2 (Q==1) decline: they sit behind the cap-bit-5
        // SET side, which the guest never takes (the emulator
        // reports ID_AA64ISAR0_EL1.AES==0 and the cap word is 0).
        // Live words: the 15 in the BoringSSL KAT GHASH loop
        // (ramdisk libcrypto.so 0x135c80), e.g. 0x0e23e210
        // (pmull v16.8h, v16.8b, v3.8b).
        if u == 0 && b21 == 1 && opc5 == 0x1C && b10 == 0 && size == 0 && !q {
            let a = self.q128(rn) & 0xFFFF_FFFF_FFFF_FFFF;
            let b = self.q128(rm) & 0xFFFF_FFFF_FFFF_FFFF;
            let mut res: u128 = 0;
            for i in 0..8 {
                let av = lane(a, 8, i);
                let bv = lane(b, 8, i);
                res = set_lane(res, 16, i, clmul8(av, bv));
            }
            self.set_q128(rd, res);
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

        // USHLL / SSHLL (T782 Step 1c build #4): opc5==0x14 with
        // immb!=0 (the UXTL arm above claims immb==0). Shift-left
        // widening: shift = imm - esz, dest esz = 2*esz, source is
        // the low (Q=0) or high (Q=1) half at esz, dest is always
        // the full 128-bit Vd. U=1 zero-extends (USHLL), U=0
        // sign-extends (SSHLL); shift==0 with U=0 is the SXTL
        // alias. esz==64 declines (no 128-bit dest). Sweep words:
        // 0x2f1aa4a6 (ushll v6.8h, v5.8b, #3), 0x6f1aa4a5
        // (ushll2 v5.8h, v5.8b, #3).
        if opc5 == 0x14 && !(u == 1 && immb == 0 && (immh == 1 || immh == 2 || immh == 4)) {
            if esz >= 64 {
                return None;
            }
            let s = imm - esz as i32;
            if s < 0 || s as u32 >= esz {
                return None;
            }
            let shift = s as u32;
            let dst_esz = esz * 2;
            let src = self.q128(rn);
            let half: u128 = if q { src >> 64 } else { src & 0xFFFF_FFFF_FFFF_FFFF };
            let nlanes = 128 / dst_esz as usize;
            let dmask2: u64 = if dst_esz == 64 { u64::MAX } else { (1u64 << dst_esz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = lane(half, esz, i);
                let w: u64 = if u == 1 { v } else { sext(v, esz) as u64 };
                let out = (w << shift) & dmask2;
                res = set_lane(res, dst_esz, i, out);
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

        // SSHR (T782 Step 1c build #4): U=0, opc5==0x00, b10==1.
        // Signed shift-right by immediate: shift = 2*esz - imm,
        // per lane the esz-bit value is sign-extended and shifted
        // right arithmetically. Sweep words: 0x4f1f0632 (sshr
        // v18.2d, v18.2d, #3), 0x4f7d0400 (sshr v0.2d, v0.2d, #3).
        if u == 0 && opc5 == 0x00 {
            let s = 2 * esz as i32 - imm;
            if s <= 0 || s as u32 > esz {
                return None;
            }
            let shift = s as u32;
            let nlanes = datasize / esz as usize;
            let src = self.q128(rn) & if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFF };
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = lane(src, esz, i);
                let out = if shift == 64 {
                    if (v >> 63) & 1 == 1 { lmask } else { 0 }
                } else {
                    (sext(v, esz) >> shift) as u64 & lmask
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

        // SSRA (T782 Step 1c build #4): U=0, opc5==0x02, b10==1.
        // Signed shift-right-and-accumulate: Vd = Vd + (Vn
        // arithmetic>>shift) per lane, wrapping add. (USRA is the
        // U=1 twin above.) Sweep words: 0x4f211677 (ssra v23.4s,
        // v19.4s, #17), 0x4f2116b7 (ssra v23.4s, v19.4s, #17).
        if u == 0 && opc5 == 0x02 {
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
                let v = lane(src, esz, i);
                let shifted = if shift == 64 {
                    if (v >> 63) & 1 == 1 { lmask } else { 0 }
                } else {
                    (sext(v, esz) >> shift) as u64 & lmask
                };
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

        // UQSHL (T782 Step 1c build #4): U=1, opc5==0x0E, b10==1.
        // Unsigned saturating shift-left by immediate: shift =
        // imm - esz; if any of the top `shift` bits of the lane are
        // nonzero, the result saturates to all-ones. CORRECTED
        // 2026-12-01: the shift-imm UQSHL opcode is 0x0E, not 0x09
        // (0x09 is the 3-register form, which is not in the
        // residual; the residual word 0x6f697461 decodes to opc5
        // 0x0E). This is the immediate form — the residual uqshl
        // word 0x6f697461 is `uqshl v1.2d, v3.2d, #41`, not the
        // 3-register form.
        // Sweep word: 0x6f697461 (libcrypto).
        if u == 1 && opc5 == 0x0E {
            let s = imm - esz as i32;
            if s < 0 || s as u32 >= esz {
                return None;
            }
            let shift = s as u32;
            let nlanes = datasize / esz as usize;
            let src = self.q128(rn) & if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFF };
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = lane(src, esz, i);
                let out = if shift == 0 {
                    v
                } else if v >> (esz - shift) != 0 {
                    lmask
                } else {
                    (v << shift) & lmask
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

        // SRI (T782 Step 1c build #13, build7-queue 06-sri.md):
        // U=1, opc5==0x08, b10==1. Shift right and insert: per
        // lane, the TOP `shift` bits are preserved from the OLD
        // destination lane and the low (esize - shift) bits are
        // (Vn >> shift) (T792 group e: the mask was inverted,
        // preserving the low bits instead). shift =
        // 2*esize - imm (same imm decode as USHR), valid 1..=esize;
        // shift == esize leaves the lane unchanged (the shifted
        // source contributes nothing and the preserved mask is
        // all-ones). The esize==64 / shift==64 case is guarded
        // like the USRA arm above (u64 >> 64 and 1u64 << 64 both
        // misbehave). Sweep words: 0x6f2744a6 (sri v6.4s, v5.4s,
        // #25), 0x6f3244f0 (sri v16.4s, v7.4s, #14, libandroid_
        // runtime crypto_scrypt).
        if u == 1 && opc5 == 0x08 {
            let s = 2 * esz as i32 - imm;
            if s <= 0 || s as u32 > esz {
                return None;
            }
            let shift = s as u32;
            let nlanes = datasize / esz as usize;
            let src = self.q128(rn) & if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFF };
            let dst = self.q128(rd) & if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFF };
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            // Keep the top `shift` bits of old Vd.
            let keep: u64 = if shift == 64 {
                u64::MAX
            } else {
                lmask & (!0u64 << (esz - shift))
            };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = lane(src, esz, i);
                let shifted = if shift == esz { 0 } else { v >> shift };
                let out = (shifted | (lane(dst, esz, i) & keep)) & lmask;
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

        // SCVTF / UCVTF (vector, fixed-point, T782 Step 1c build
        // #13, sweep item 5): U=0/U=1, opc5==0x1C. Each lane
        // converts from fixed-point integer to float with fbits =
        // 2*esz - imm fractional bits. fbits lands in 1..=esz by
        // construction of the immh encoding, and the assembler
        // rejects #0 (so fbits==0 never reaches this arm); esz==8
        // has no float form and declines. The scale is an exact
        // power of two, so one f64 round trip plus a single
        // narrowing conversion matches ARM's single rounding.
        // CORRECTION to the sweep: opc5 is 0x1C, not 0x1D — the
        // assembler pins it (scvtf v0.4s, #1 = 0x4f3fe400, bits
        // [15:11] = 11100). Sweep words: 0x4f3fe400 (scvtf v0.4s,
        // #1), 0x6f40e400 (ucvtf v0.2d, #64).
        if opc5 == 0x1C {
            if esz < 16 {
                return None;
            }
            let fbits = 2 * esz as i32 - imm;
            if fbits < 1 || fbits as u32 > esz {
                return None;
            }
            let scale = 2f64.powi(-fbits);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFF };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = lane(a, esz, i);
                let base = if u == 0 { sext(v, esz) as f64 } else { v as f64 };
                let f = base * scale;
                let out: u64 = match esz {
                    16 => f32_to_f16_bits(f as f32) as u64,
                    32 => (f as f32).to_bits() as u64,
                    _ => f.to_bits(),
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

        // FCVTZS / FCVTZU (vector, fixed-point, T782 Step 1c build
        // #13, sweep item 5): U=0/U=1, opc5==0x1F. Each lane
        // converts from float to fixed-point integer with fbits =
        // 2*esz - imm fractional bits (fbits in 1..=esz; the
        // assembler rejects #0). Truncate toward zero, saturate
        // to the dest range, NaN -> 0 — Rust `as` saturation
        // matches ARM here. Sweep words: 0x4f3ffc00 (fcvtzs v0.4s,
        // #1), 0x6f7bfc00 (fcvtzu v0.2d, #5).
        if opc5 == 0x1F {
            if esz < 16 {
                return None;
            }
            let fbits = 2 * esz as i32 - imm;
            if fbits < 1 || fbits as u32 > esz {
                return None;
            }
            let scale = 2f64.powi(fbits);
            let nlanes = datasize / esz as usize;
            let a = self.q128(rn) & if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFF };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = lane(a, esz, i);
                let base = match esz {
                    16 => f16_bits_to_f32(v as u16) as f64,
                    32 => f32::from_bits(v as u32) as f64,
                    _ => f64::from_bits(v),
                };
                let f = base * scale;
                let out: u64 = if u == 0 {
                    match esz {
                        16 => (f as i16 as u64) & 0xFFFF,
                        32 => (f as i32 as u64) & 0xFFFF_FFFF,
                        _ => f as i64 as u64,
                    }
                } else {
                    match esz {
                        16 => f as u16 as u64,
                        32 => f as u32 as u64,
                        _ => f as u64,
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

        // SRSHR / URSHR (T782 B17): opc5==0x04, U=0/U=1.
        // Rounding shift right: shift = 2*esz - imm (1..=esz);
        // add 1<<(shift-1) before shifting. Signed uses i128
        // math (shift==64 cannot overflow); unsigned uses u128.
        if opc5 == 0x04 {
            let s = 2 * esz as i32 - imm;
            if s <= 0 || s as u32 > esz {
                return None;
            }
            let shift = s as u32;
            let nlanes = datasize / esz as usize;
            let src = self.q128(rn) & if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFF };
            let lmask: u64 = if esz == 64 { u64::MAX } else { (1u64 << esz) - 1 };
            let mut res: u128 = 0;
            for i in 0..nlanes {
                let v = lane(src, esz, i);
                let out: u64 = if u == 0 {
                    (((sext(v, esz) as i128 + (1i128 << (shift - 1))) >> shift) as u64) & lmask
                } else {
                    (((v as u128 + (1u128 << (shift - 1))) >> shift) as u64) & lmask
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

        // SRSRA / URSRA (T782 B17): opc5==0x06, U=0/U=1.
        // Rounding shift right and accumulate into Rd (the old
        // dest lane is added, wrapping at esz). Same shift
        // decoding as SRSHR.
        if opc5 == 0x06 {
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
                let v = lane(src, esz, i);
                let shifted: u64 = if u == 0 {
                    (((sext(v, esz) as i128 + (1i128 << (shift - 1))) >> shift) as u64) & lmask
                } else {
                    (((v as u128 + (1u128 << (shift - 1))) >> shift) as u64) & lmask
                };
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

        // RSHRN / SQRSHRN / SQRSHRUN / SQSHRUN (T782 B17):
        // narrowing shifts. Dest esz = esz (8/16/32 only), source
        // esz = 2*esz (always the full 128-bit Vn), shift =
        // 2*esz - imm (1..=esz). Rounding variants add
        // 1<<(shift-1) to the full-width source lane; saturating
        // variants clamp to the dest range (signed for SQRSHRN,
        // unsigned for SQRSHRUN/SQSHRUN). Q selects the DEST half
        // (Q=0 low, Q=1 high, low preserved) — the same write
        // pattern as the SHRN tail below.
        if (u == 0 && (opc5 == 0x11 || opc5 == 0x13)) || (u == 1 && (opc5 == 0x11 || opc5 == 0x10)) {
            if esz > 32 {
                return None;
            }
            let s = 2 * esz as i32 - imm;
            if s <= 0 || s as u32 > esz {
                return None;
            }
            let shift = s as u32;
            let src_esz = esz * 2;
            let src = self.q128(rn);
            let nsrc = 128 / src_esz as usize;
            // op: 0=RSHRN, 1=SQRSHRN, 2=SQRSHRUN, 3=SQSHRUN.
            let op = match (u, opc5) {
                (0, 0x11) => 0u8,
                (0, 0x13) => 1,
                (1, 0x11) => 2,
                (1, 0x10) => 3,
                _ => return None,
            };
            let mut narrow: u64 = 0;
            for i in 0..nsrc {
                let v = lane(src, src_esz, i);
                let shifted: i128 = match op {
                    0 | 1 | 2 => (sext(v, src_esz) as i128 + (1i128 << (shift - 1))) >> shift,
                    _ => sext(v, src_esz) as i128 >> shift,
                };
                let out: u64 = match op {
                    0 => (shifted as u64) & ((1u64 << esz) - 1),
                    1 => {
                        let lo = -(1i128 << (esz - 1));
                        let hi = (1i128 << (esz - 1)) - 1;
                        (shifted.clamp(lo, hi) as u64) & ((1u64 << esz) - 1)
                    }
                    _ => {
                        let hi = (1i128 << esz) - 1;
                        (shifted.clamp(0, hi) as u64) & ((1u64 << esz) - 1)
                    }
                };
                narrow = set_lane(narrow as u128, esz, i, out) as u64;
            }
            if q {
                let lo = self.machine.cpu[0].qregs[rd][0];
                self.set_q128(rd, lo as u128 | ((narrow as u128) << 64));
            } else {
                self.set_q64(rd, narrow);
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
    // LD1 (1-4 registers) / LD2 / LD3 / LD4 (multiple structure).
    // opc 0x0 = LD4 interleaved, 0x8 = LD2 interleaved (Build 3),
    // 0x4 = LD3 interleaved (Build 4), 0x7/0xA/0x6/0x2 = LD1 with
    // 1/2/3/4 registers, contiguous.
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
            0x4 => (true, 3), // Build #4: LD3 interleaved.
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
    // 0x8 = ST2 interleaved, 0x4 = ST3 interleaved (Build 4),
    // 0x7/0xA/0x6/0x2 = ST1 with 1/2/3/4 registers, contiguous),
    // same post-index writeback (Rm==31 immediate = bytes
    // transferred, else Rn += Xm). Fault order: the buffer is built
    // first, the store runs, and the writeback + PC advance happen
    // only on success.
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
            0x4 => (true, 3), // Build #4: ST3 interleaved.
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
        if (word & 0xBF00_0000) != 0x0D00_0000 || (word >> 22) & 1 == 0 {
            return None;
        }
        let opc = (word >> 12) & 0xF;
        if opc != 0xC && opc != 0xE {
            return None;
        }
        let q = (word >> 30) & 1 == 1;
        let rm = (word >> 16) & 0x1F;
        let post_index = (word >> 23) & 1 == 1;
        if !post_index && rm != 0 {
            return None;
        }
        // Build #4: LD2R/LD3R/LD4R. nregs = 1 + bit21 + 2*bit13
        // (LD1R: opc 0xC, bit21=0; LD2R: 0xC, bit21=1; LD3R: 0xE,
        // bit21=0; LD4R: 0xE, bit21=1). The single element is
        // replicated to all lanes of each of the nregs registers.
        // The mask above is widened (bit21 is part of the
        // register-count encoding). Sweep words: 0x4d60e960
        // (ld4r {v0.4s-v3.4s}, [x11]), 0x4dffe8a5 (ld4r
        // {v5.4s-v8.4s}, [x5], #16).
        let nregs = 1usize + ((word >> 21) & 1) as usize + 2 * ((word >> 13) & 1) as usize;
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
        for j in 0..nregs {
            let rj = (rt + j) % 32;
            if q {
                self.set_q128(rj, res);
            } else {
                self.set_q64(rj, res as u64);
            }
        }
        if post_index {
            let wb = if rm == 31 {
                base.wrapping_add((nregs * esz_bytes) as u64)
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
        if (word & 0xBF00_0000) != 0x0D00_0000 || (word >> 22) & 1 == 0 {
            return None;
        }
        let size_code = (word >> 14) & 0x3;
        if size_code == 0b11 {
            return None;
        }
        let q = (word >> 30) & 1 == 1;
        let rm = (word >> 16) & 0x1F;
        let post_index = (word >> 23) & 1 == 1;
        if !post_index && rm != 0 {
            return None;
        }
        // Build #4: LD2/LD3/LD4 single-structure. nregs = 1 + bit21
        // + 2*bit13 (LD1: bit21=0, bit13=0; LD2: bit21=1; LD3:
        // bit13=1; LD4: bit21=1, bit13=1). The bit13==0 requirement
        // is dropped (it was the LD1-only pin). Each register gets
        // one element at the indexed lane, from consecutive
        // addresses. The mask above is widened (bit21 is part of
        // the register-count encoding).
        let nregs = 1usize + ((word >> 21) & 1) as usize + 2 * ((word >> 13) & 1) as usize;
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
        let dmask: u128 = if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFF };
        let base = self.read_gp(rn, true);
        // Load all elements first (into a temp buffer), then write
        // the registers, so a fault mid-transfer leaves no partial
        // register state.
        let mut vals = [0u64; 4];
        for j in 0..nregs {
            let mut buf = [0u8; 8];
            match self.fp_mem_load(base.wrapping_add((j * esz_bytes) as u64), &mut buf[..esz_bytes]) {
                Some(Ok(())) => {}
                Some(Err(r)) => return Some(Err(r)),
                None => return None,
            }
            let mut lane_bytes = [0u8; 8];
            lane_bytes[..esz_bytes].copy_from_slice(&buf[..esz_bytes]);
            vals[j] = u64::from_le_bytes(lane_bytes);
        }
        for j in 0..nregs {
            let rj = (rt + j) % 32;
            let mut res = self.q128(rj) & dmask;
            res = set_lane(res, esz, index, vals[j]);
            if q {
                self.set_q128(rj, res);
            } else {
                self.set_q64(rj, res as u64);
            }
        }
        if post_index {
            let wb = if rm == 31 {
                base.wrapping_add((nregs * esz_bytes) as u64)
            } else {
                base.wrapping_add(self.read_gp(rm as usize, true))
            };
            self.write_gp(rn, wb, true);
        }
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // ------------------------------------------------------------------
    // T782 Step 1c build #4: ST1 (single structure) — store one lane
    // of each of 1-4 registers. Mirror of fp_ld1_single: same
    // size_code / index decode, same nregs = 1 + bit21 + 2*bit13,
    // same post-index writeback (immediate amount = nregs *
    // esz_bytes). size_code==3 (ST1R) declines. The lanes are read
    // first and the whole range is pre-validated (Build 11), so a
    // fault mid-transfer leaves no partial memory state — the old
    // per-lane stores committed lane 0 before a later lane faulted.
    // Sweep words: 0x0d0091c0 (st1 {v0.s}[1], [x14], libart),
    // 0x4d008624 (st1 {v4.d}[1], [x17], libart),
    // 0x4d207972 (st4 {v18.h-v21.h}[7], [x11], libcrypto).
    // ------------------------------------------------------------------
    fn fp_st1_single(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        if (word & 0xBF00_0000) != 0x0D00_0000 || (word >> 22) & 1 == 1 {
            return None;
        }
        let size_code = (word >> 14) & 0x3;
        if size_code == 0b11 {
            return None;
        }
        let q = (word >> 30) & 1 == 1;
        let rm = (word >> 16) & 0x1F;
        let post_index = (word >> 23) & 1 == 1;
        if !post_index && rm != 0 {
            return None;
        }
        let nregs = 1usize + ((word >> 21) & 1) as usize + 2 * ((word >> 13) & 1) as usize;
        let bit10 = (word >> 10) & 1;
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
        let base = self.read_gp(rn, true);
        // Read all lanes first, then store, so a fault mid-transfer
        // leaves no partial memory state.
        let mut vals = [0u64; 4];
        for j in 0..nregs {
            let rj = (rt + j) % 32;
            vals[j] = lane(self.q128(rj), esz, index);
        }
        // T782 Build 11: pre-validate the whole contiguous lane range
        // before storing any lane (nregs > 1 used to commit lane 0
        // before a later lane faulted).
        match self.validate_va_range(base, Access::Write, (nregs * esz_bytes) as u64) {
            Some(Ok(())) => {}
            Some(Err(r)) => return Some(Err(r)),
            None => return None,
        }
        for j in 0..nregs {
            let addr = base.wrapping_add((j * esz_bytes) as u64);
            match self.fp_mem_store(addr, &vals[j].to_le_bytes()[..esz_bytes]) {
                Some(Ok(())) => {}
                Some(Err(r)) => return Some(Err(r)),
                None => return None,
            }
        }
        if post_index {
            let wb = if rm == 31 {
                base.wrapping_add((nregs * esz_bytes) as u64)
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
        let rm = (word >> 16) & 0x1F;
        let opc5 = (word >> 11) & 0x1F;
        let b10 = (word >> 10) & 1;
        // Build #4: Rm==1 is REQUIRED. Without it, FADDP-scalar
        // words (U=1, opc5==0x1B, b10==0, Rm==16) were mis-claimed
        // as UCVTF. U=0 is the SCVTF twin (signed source).
        // Sweep words: 0x5e21d800 (scvtf s0, s0, libart),
        // 0x5e61d800 (scvtf d0, d0, libart/libprocessgroup),
        // 0x7e61d800 (ucvtf d0, d0).
        if !q || b21 != 1 || rm != 1 || opc5 != 0x1B || b10 != 0 {
            return None;
        }
        let rn = ((word >> 5) & 0x1F) as usize;
        let rd = (word & 0x1F) as usize;
        let bits: u64 = match size {
            0 => {
                let v = self.q128(rn) as u32;
                if u == 1 {
                    (v as f32).to_bits() as u64
                } else {
                    (v as i32 as f32).to_bits() as u64
                }
            }
            1 => {
                let v = self.q128(rn) as u64;
                if u == 1 {
                    (v as f64).to_bits()
                } else {
                    (v as i64 as f64).to_bits()
                }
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

    // ------------------------------------------------------------------
    // T782 Step 1c build #4: FADDP (scalar) — AdvSIMD scalar copy
    // class (bits[28:24]==11110), Q=1, U=1, bit21=1, Rm==0b10000,
    // opc5==0x1B, bit10==0, size==0 (S, .2s) / 1 (D, .2d). Adds the
    // two lanes of Vn (floating-point) into the scalar Vd. (The
    // integer ADDP-scalar is fp_addp_scalar above: U=0, size==3,
    // Rm==17, opc5==0x17.) Sweep words: 0x7e70d8a6 (faddp d6,
    // v5.2d, libart), 0x7e30d842 (faddp s2, v1.2s).
    // ------------------------------------------------------------------
    fn fp_faddp_scalar(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        let q = (word >> 30) & 1 == 1;
        let u = (word >> 29) & 1;
        let size = (word >> 22) & 0x3;
        let b21 = (word >> 21) & 1;
        let rm = (word >> 16) & 0x1F;
        let opc5 = (word >> 11) & 0x1F;
        let b10 = (word >> 10) & 1;
        if !q || u != 1 || size > 1 || b21 != 1 || rm != 0b10000 || opc5 != 0x1B || b10 != 0 {
            return None;
        }
        let rn = ((word >> 5) & 0x1F) as usize;
        let rd = (word & 0x1F) as usize;
        let v = self.q128(rn);
        if size == 1 {
            let a = f64::from_bits(v as u64);
            let b = f64::from_bits((v >> 64) as u64);
            self.set_q64(rd, (a + b).to_bits());
        } else {
            let a = f32::from_bits(v as u32);
            let b = f32::from_bits((v >> 32) as u32);
            self.set_q64(rd, (a + b).to_bits() as u64);
        }
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // ------------------------------------------------------------------
    // T782 Step 1c build #13: CMHI (scalar, D) — AdvSIMD scalar
    // copy class (bits[28:24]==11110), Q=1, U=1, bit21=1,
    // opc5==0x06, bit10==0, size==3. Unsigned scalar compare,
    // higher: the Dd scalar is all-ones if the low 64 bits of Vn
    // are unsigned-greater than the low 64 bits of Vm, else 0
    // (set_q64: a scalar D write zeroes the upper half). Only
    // the D form exists in the queue; the other scalar compare
    // opcodes (CMGT/CMGE/CMHS/CMEQ-scalar) stay unclaimed.
    // Sweep word: 0x7ee13402 (cmhi d2, d0, d1, libart
    // TimingLogger::Dump).
    // ------------------------------------------------------------------
    fn fp_scalar_cmp(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        let q = (word >> 30) & 1 == 1;
        let u = (word >> 29) & 1;
        let size = (word >> 22) & 0x3;
        let b21 = (word >> 21) & 1;
        let rm = ((word >> 16) & 0x1F) as usize;
        let opc5 = (word >> 11) & 0x1F;
        let b10 = (word >> 10) & 1;
        if !q || u != 1 || size != 3 || b21 != 1 || opc5 != 0x06 || b10 != 1 {
            return None;
        }
        let rn = ((word >> 5) & 0x1F) as usize;
        let rd = (word & 0x1F) as usize;
        let a = self.q128(rn) as u64;
        let b = self.q128(rm) as u64;
        self.set_q64(rd, if a > b { u64::MAX } else { 0 });
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // ------------------------------------------------------------------
    // T782 Step 1c build #4: FCVTZS / FCVTZU (scalar, integer) —
    // AdvSIMD scalar copy class (bits[28:24]==11110), Q=1, bit21=1,
    // Rm==0b00001, opc5==0x17, bit10==0, size==2 (S) / 3 (D)
    // (bit23==1 is part of the opcode; bit22 selects S/D). Converts
    // the FP value in Vn to an integer in Vd, truncating toward
    // zero and saturating (T792 group b: this arm previously
    // executed the reverse int->FP op, which is SCVTF/UCVTF at
    // opc5==0x1B in fp_scalar_cvt): U=0 is FCVTZS (signed dest),
    // U=1 is FCVTZU (unsigned dest). Sweep words:
    // 0x5ea1b801 (fcvtzs s1, s0), 0x5ee1b801 (fcvtzs d1, d0),
    // 0x7ea1b801 (fcvtzu s1, s0).
    // ------------------------------------------------------------------
    fn fp_scalar_fcvt(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        let q = (word >> 30) & 1 == 1;
        let u = (word >> 29) & 1;
        let size = (word >> 22) & 0x3;
        let b21 = (word >> 21) & 1;
        let rm = (word >> 16) & 0x1F;
        let opc5 = (word >> 11) & 0x1F;
        let b10 = (word >> 10) & 1;
        if !q || b21 != 1 || rm != 1 || opc5 != 0x17 || b10 != 0 || (size != 2 && size != 3) {
            return None;
        }
        let rn = ((word >> 5) & 0x1F) as usize;
        let rd = (word & 0x1F) as usize;
        let v = self.q128(rn);
        // Rust float->int `as` truncates toward zero, saturates,
        // and maps NaN to 0, matching ARM FCVTZS/FCVTZU.
        let bits: u64 = if size == 3 {
            let f = f64::from_bits(v as u64);
            if u == 1 {
                f as u64
            } else {
                f as i64 as u64
            }
        } else {
            let f = f32::from_bits(v as u32);
            if u == 1 {
                f as u32 as u64
            } else {
                f as i32 as u32 as u64
            }
        };
        self.set_q64(rd, bits);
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
            // T782 Build 10: one fault-atomic fp_mem_store for all 32
            // bytes; the old flat two-half write spilled a straddling
            // half onto the wrong physical page (expert #55).
            let mut buf = [0u8; 32];
            buf[0..8].copy_from_slice(&lo.to_le_bytes());
            buf[8..16].copy_from_slice(&hi.to_le_bytes());
            buf[16..24].copy_from_slice(&lo2.to_le_bytes());
            buf[24..32].copy_from_slice(&hi2.to_le_bytes());
            match self.fp_mem_store(addr, &buf) {
                Some(Ok(())) => {}
                Some(Err(r)) => return Some(Err(r)),
                None => return None,
            }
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
        // Index modes (bits[24:23]): 0b10 signed offset, 0b11
        // pre-index, 0b01 post-index, 0b00 non-temporal. imm7 is
        // ALWAYS sign-extended (T792 group a: the signed-offset
        // mode previously added the unsigned imm7, corrupting
        // every negative-offset LDP/STP, e.g. [x29, #-224]).
        let (addr, wb) = if bit24 == 1 && bit23 == 0 {
            (base.wrapping_add((imm7_sext as u64).wrapping_mul(8)), None)
        } else if bit24 == 1 && bit23 == 1 {
            let a = base.wrapping_add((imm7_sext as u64).wrapping_mul(8));
            (a, Some(a))
        } else if bit24 == 0 && bit23 == 1 {
            (base, Some(base.wrapping_add((imm7_sext as u64).wrapping_mul(8))))
        } else {
            // Non-temporal (LDNP/STNP D): signed offset, no wb.
            (base.wrapping_add((imm7_sext as u64).wrapping_mul(8)), None)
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
            // T782 Build 10: one fault-atomic fp_mem_store for both
            // halves; the old flat writes spilled a straddling half
            // onto the wrong physical page (expert #55).
            let mut buf = [0u8; 16];
            buf[0..8].copy_from_slice(&lo.to_le_bytes());
            buf[8..16].copy_from_slice(&hi.to_le_bytes());
            match self.fp_mem_store(addr, &buf) {
                Some(Ok(())) => {}
                Some(Err(r)) => return Some(Err(r)),
                None => return None,
            }
        }
        if let Some(wbaddr) = wb {
            self.write_gp(rn, wbaddr, true);
        }
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // ------------------------------------------------------------------
    // T782 Step 1c build #4: LDP / STP (S pairs). Mirror of
    // fp_ldp_stp_d with 4-byte scale. Index modes: (bit24,bit23) =
    // (1,0) unsigned offset (imm7*4), (1,1) pre-index
    // (imm7_sext*4, wb), (0,1) post-index (imm7_sext*4, wb),
    // (0,0) non-temporal (imm7_sext*4, no wb — the D-form returns
    // None here, but STNP-S is in the residual). Loads fill both
    // registers only after both halves load (fault-order); stores
    // translate both halves before writing either. Sweep words:
    // 0x2d400660 (ldp s0, s1, [x19]), 0x2d4307e0 (ldp s0, s1,
    // [sp, #24]), 0x2c38764d (stnp s13, s29, [x18, #-64]).
    // ------------------------------------------------------------------
    fn fp_ldp_stp_s(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        let is_load = (word >> 22) & 1 == 1;
        let bit24 = (word >> 24) & 1;
        let bit23 = (word >> 23) & 1;
        let imm7 = ((word >> 15) & 0x7F) as i64;
        let imm7_sext = (imm7 << 57) >> 57;
        let rt2 = ((word >> 10) & 0x1F) as usize;
        let rn = ((word >> 5) & 0x1F) as usize;
        let rt = (word & 0x1F) as usize;
        let base = self.read_gp(rn, true);
        // Signed-offset mode sign-extends imm7 (T792 group a).
        let (addr, wb) = if bit24 == 1 && bit23 == 0 {
            (base.wrapping_add((imm7_sext as u64).wrapping_mul(4)), None)
        } else if bit24 == 1 && bit23 == 1 {
            let a = base.wrapping_add((imm7_sext as u64).wrapping_mul(4));
            (a, Some(a))
        } else if bit24 == 0 && bit23 == 1 {
            (base, Some(base.wrapping_add((imm7_sext as u64).wrapping_mul(4))))
        } else {
            // Non-temporal (STNP-S / LDNP-S): signed offset, no wb.
            (base.wrapping_add((imm7_sext as u64).wrapping_mul(4)), None)
        };
        if is_load {
            let mut b0 = [0u8; 4];
            match self.fp_mem_load(addr, &mut b0) {
                Some(Ok(())) => {}
                Some(Err(r)) => return Some(Err(r)),
                None => return None,
            }
            let mut b1 = [0u8; 4];
            match self.fp_mem_load(addr.wrapping_add(4), &mut b1) {
                Some(Ok(())) => {}
                Some(Err(r)) => return Some(Err(r)),
                None => return None,
            }
            self.set_q64(rt, u32::from_le_bytes(b0) as u64);
            self.set_q64(rt2, u32::from_le_bytes(b1) as u64);
        } else {
            let lo = self.machine.cpu[0].qregs[rt][0] as u32;
            let hi = self.machine.cpu[0].qregs[rt2][0] as u32;
            // T782 Build 10: one fault-atomic fp_mem_store for both
            // halves; the old flat writes spilled a straddling half
            // onto the wrong physical page (expert #55).
            let mut buf = [0u8; 8];
            buf[0..4].copy_from_slice(&lo.to_le_bytes());
            buf[4..8].copy_from_slice(&hi.to_le_bytes());
            match self.fp_mem_store(addr, &buf) {
                Some(Ok(())) => {}
                Some(Err(r)) => return Some(Err(r)),
                None => return None,
            }
        }
        if let Some(wbaddr) = wb {
            self.write_gp(rn, wbaddr, true);
        }
        self.advance_pc(pc);
        Some(Ok(()))
    }

    // ------------------------------------------------------------------
    // T782 B18: FP LDR literal — LDR S/D/Q, [PC, #imm19*4].
    // opc 011 V 00 imm19 Rt, bits[29:24] == 011100 (V=1).
    // opc 00 = S (4 bytes), 01 = D (8), 10 = Q (16); opc 11 is
    // unallocated and declines (loud U1 halt). Address is PC +
    // sign_extend(imm19, 19)*4; the load uses the chunked
    // fp_mem_load (page-straddling safe, fault-order atomic).
    // Writeback follows the ARM V-register rules: S zeroes
    // bits[127:32], D zeroes bits[127:64], Q writes all 128.
    // MMIO (fp_mem_load None) declines to §24/U1, as with the
    // other FP load arms.
    // ------------------------------------------------------------------
    fn fp_ldr_literal(&mut self, word: u32, pc: u64) -> Option<Result<(), HaltReason>> {
        if (word >> 24) & 0x3F != 0x1C {
            return None;
        }
        let opc = (word >> 30) & 0x3;
        let nbytes: usize = match opc {
            0b00 => 4,  // LDR S
            0b01 => 8,  // LDR D
            0b10 => 16, // LDR Q
            _ => return None, // opc 11 unallocated
        };
        let rt = (word & 0x1F) as usize;
        let imm19 = ((word >> 5) & 0x7FFFF) as i64;
        let offset = ((imm19 << 45) >> 45) * 4; // sign-extend 19 bits
        let addr = pc.wrapping_add(offset as u64);
        let mut buf = [0u8; 16];
        match self.fp_mem_load(addr, &mut buf[..nbytes]) {
            Some(Ok(())) => {}
            Some(Err(r)) => return Some(Err(r)),
            None => return None,
        }
        match opc {
            0b00 => self.set_q64(rt, u32::from_le_bytes(buf[0..4].try_into().unwrap()) as u64),
            0b01 => self.set_q64(rt, u64::from_le_bytes(buf[0..8].try_into().unwrap())),
            _ => {
                let lo = u64::from_le_bytes(buf[0..8].try_into().unwrap());
                let hi = u64::from_le_bytes(buf[8..16].try_into().unwrap());
                self.set_q128(rt, lo as u128 | ((hi as u128) << 64));
            }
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
        // T782 Build 15a (B15-1): opc1 == 1 (the Q form) is UNDEFINED
        // unless size == 00. Without this guard an UNDEFINED word with
        // size != 00 would execute as a plain STR/LDR instead of
        // faulting (pre-existing leniency, fail-closed here). The
        // encoding rule does not depend on regoff, so the guard covers
        // the unscaled/immediate forms too.
        if opc1 == 1 && size != 0 {
            return None;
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
                0b011 => self.read_gp_xzr(rm, true), // LSL: 64-bit index, Rm=31 is XZR.
                0b010 => self.read_gp_xzr(rm, false), // UXTX: 32-bit index.
                // T782 Step 1b: SXTW sign-extends Wm; SXTX is a 64-bit
                // index (same as LSL with S applied below).
                0b110 => ((self.read_gp_xzr(rm, false) as u32 as i32) as i64) as u64,
                0b111 => self.read_gp_xzr(rm, true),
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
