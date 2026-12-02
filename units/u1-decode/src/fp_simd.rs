//! Floating-point and SIMD instruction decoder family.
//!
//! Follows LLD Box Pure Function & Explicit Contract Rule:
//! Pure, deterministic mapping from 32-bit word -> Option<InsnKind>.
//! No hidden internal state, no mutable shared state, no covert side effects.

use pathn_contracts::cpu::InsnKind;

/// Decode Floating-point and SIMD instructions.
///
/// Dispatched from `lib.rs` when bits[28:25] in {0b0111, 0b1111, 0b0110, 0b1110}.
pub fn decode(word: u32) -> Option<InsnKind> {
    // 0. AdvSIMD pair load/store (ARM ARM C7.2.6, Track T631): the pair
    // family is opc(2) 101 V L imm7 Rt2 Rn Rt; the V=1 form (bits[29:25]
    // == 0b10110) is the SIMD form. Only opc == 0b10 (128-bit Q) has
    // architectural state in this engine, so only it classifies as
    // LoadStore; S/D pair forms (opc 00/01) fall through to None
    // (Illegal) — no S/D register file exists. This branch goes first:
    // every FP family has bit29 == 0, so no FP word can match 0b10110.
    if (word >> 25) & 0x1F == 0b10110 && (word >> 30) & 0x3 == 0b10 {
        return Some(InsnKind::LoadStore);
    }

    // 0b. Load/store register (register offset), FP/SIMD (T782 Build 15a):
    // size 111 V 01 opc 1 Rm option S 10 Rn Rt
    // with bits[29:24] == 0b111100 (V=1), bit 21 == 1, bits[11:10] == 10.
    // Lives here, not in ldst.rs: classify() routes bits[28:25] == 0b1110
    // to this module, so an arm in ldst.rs can never fire for these words
    // (ldst only sees 0b0100/0b1100, where bits[29:24] == 0b111100 is
    // impossible). The FP word space executes in the U12 fast path
    // (u12 fp_simd.rs), so U2 never sees it; classification here keeps
    // the sweep honest.
    if (word >> 24) & 0x3F == 0b111100 && (word >> 21) & 1 == 1 && (word >> 10) & 0x3 == 0b10 {
        return Some(InsnKind::LoadStore);
    }

    // 0c. Load/store literal, FP/SIMD (T782 Build 18):
    // opc 011 V 00 imm19 Rt with bits[29:24] == 0b011100 (V=1).
    // opc 00 = LDR S, 01 = LDR D, 10 = LDR Q; opc 11 unallocated.
    // Lives here, not in ldst.rs: classify() routes bits[28:25] ==
    // 0b1110 to this module, so an arm in ldst.rs can never fire
    // for these words (ldst only sees 0b0100/0b1100, where
    // bits[29:24] == 0b011100 is impossible). The U12 fast path
    // executes the load (fp_ldr_literal); U2 traps honestly
    // (R_FP_UNSUPPORTED) — IrOp has no scalar FP load.
    if let Some(kind) = decode_fp_ldr_literal(word) {
        return Some(kind);
    }

    // 1. Conversion between floating-point and integer (ARM ARM C7.2.14)
    // sf 00 11110 type 1 rmode opcode Rn Rd
    if let Some(kind) = decode_float_int_conversion(word) {
        return Some(kind);
    }

    // 2. Floating-point immediate (ARM ARM C7.2.13)
    // 000 11110 type 1 imm8 100 00 Rd
    if let Some(kind) = decode_fp_imm(word) {
        return Some(kind);
    }

    // 3. Floating-point compare & conditional compare (ARM ARM C7.2.10)
    // FCMP:  000 11110 type 1 Rm 00100 Rn 0 op 00
    // FCCMP: 000 11110 type 1 Rm cond  01 Rn 0 op nzcv
    if let Some(kind) = decode_fp_compare(word) {
        return Some(kind);
    }

    // 4. Floating-point conditional select (ARM ARM C7.2.9)
    // 000 11110 type 1 Rm cond 11 Rn Rd
    if let Some(kind) = decode_fp_cond_select(word) {
        return Some(kind);
    }

    // 5. Floating-point data-processing (1 source) (ARM ARM C7.2.12)
    // 000 11110 type 1 0000 opcode Rn Rd
    if let Some(kind) = decode_fp_data_proc_1source(word) {
        return Some(kind);
    }

    // 6. Floating-point data-processing (2 sources) (ARM ARM C7.2.11)
    // 000 11110 type 1 Rm opcode 10 Rn Rd
    if let Some(kind) = decode_fp_data_proc_2source(word) {
        return Some(kind);
    }

    // 7. Floating-point data-processing (3 sources) (ARM ARM C7.2.8)
    // 000 11111 type 0 o1 Rm o0 Ra Rn Rd
    if let Some(kind) = decode_fp_data_proc_3source(word) {
        return Some(kind);
    }

    // 8. FABD (scalar) (T782 Build 16): AdvSIMD scalar two-register
    // miscellaneous — top byte 0x7E, type 10 = S / 11 = D, opcode
    // bits[15:10] 110101. Assembler-verified: fabd s0,s0,s1 =
    // 0x7ea1d400 (the
    // halt word), fabd d0,d0,d1 = 0x7ee1d400; no H form (assembler
    // rejects fabd h). Reachable: classify() routes
    // bits[28:25] == 1111 to this module.
    if let Some(kind) = decode_fabd_scalar(word) {
        return Some(kind);
    }

    // 9. T782 B17 vector batch: AdvSIMD three-same / two-reg-misc
    // (0x0E), by-element and shift-imm (0x0F). These go last:
    // no earlier arm claims 0x0E/0x0F words, and the new arms
    // mirror the u12 fast-path guards exactly, so a word U1
    // claims always executes there. Scalar shift (0x5F/0x7F) is
    // deliberately NOT classified here: in U1 that class routes
    // to branch/system, not fp_simd — the fast path alone moves
    // those words out of D4.
    if let Some(kind) = decode_simd_3reg_vec(word) {
        return Some(kind);
    }
    if let Some(kind) = decode_simd_byelem(word) {
        return Some(kind);
    }
    if let Some(kind) = decode_simd_shift_imm(word) {
        return Some(kind);
    }

    None
}

/// Decode floating-point load/store literal (LDR S/D/Q):
/// opc 011 V 00 imm19 Rt, bits[29:24] == 0b011100 (V=1).
/// opc 00 = S (4 bytes), 01 = D (8 bytes), 10 = Q (16 bytes);
/// opc 11 is unallocated. Address is PC + sign_extend(imm19, 19)*4.
/// T782 Build 18: the B17b boot wall word 0x1C0008E8 (ldr s8, 0x11c)
/// and the whole 72-word B18 sweep matrix were D4 u1-illegal here.
fn decode_fp_ldr_literal(word: u32) -> Option<InsnKind> {
    if (word >> 24) & 0x3F != 0b011100 {
        return None;
    }
    match (word >> 30) & 0x3 {
        0b00 | 0b01 | 0b10 => Some(InsnKind::LoadStore),
        _ => None, // opc 11 unallocated
    }
}

/// Decode conversion between floating-point and integer:
/// SCVTF, UCVTF, FCVTZS, FCVTZU, FCVTAS, FCVTAU, FCVTPS, FCVTPU, FCVTMS, FCVTMU, FCVTNS, FCVTNU,
/// and FMOV (general <-> FP register).
fn decode_float_int_conversion(word: u32) -> Option<InsnKind> {
    // Bits[30:24] == 0b0011110, bit[21] == 1
    if (word >> 24) & 0x7F != 0b0011110 || ((word >> 21) & 1) != 1 {
        return None;
    }

    let sf = (word >> 31) & 1;
    let type_bits = (word >> 22) & 0x3;
    // type: 00 = Single, 01 = Double. 10 / 11 are reserved.
    if type_bits > 1 {
        return None;
    }

    let rmode = (word >> 19) & 0x3;
    let opcode = (word >> 16) & 0x7;
    let scale = (word >> 10) & 0x3F;

    // Integer conversion: scale == 0 (fixed-point scale is not yet modeled).
    if scale != 0 {
        return None;
    }

    match rmode {
        // rmode == 0b00:
        // 000: FCVTNS, 001: FCVTNU, 010: SCVTF, 011: UCVTF, 100: FCVTAS, 101: FCVTAU,
        // 110: FMOV (FP to general), 111: FMOV (general to FP)
        0b00 => match opcode {
            0b000 | 0b001 | 0b010 | 0b011 | 0b100 | 0b101 => Some(InsnKind::DataProc),
            // FMOV int <-> FP:
            // 32-bit (sf=0) requires Single (type=0); 64-bit (sf=1) requires Double (type=1).
            0b110 | 0b111 => {
                if sf == type_bits {
                    Some(InsnKind::DataProc)
                } else {
                    None // sf != type is unallocated / top-half move
                }
            }
            _ => None,
        },
        // rmode == 0b01: FCVTPS (000), FCVTPU (001)
        0b01 => match opcode {
            0b000 | 0b001 => Some(InsnKind::DataProc),
            _ => None,
        },
        // rmode == 0b10: FCVTMS (000), FCVTMU (001)
        0b10 => match opcode {
            0b000 | 0b001 => Some(InsnKind::DataProc),
            _ => None,
        },
        // rmode == 0b11: FCVTZS (000), FCVTZU (001) - round toward zero
        0b11 => match opcode {
            0b000 | 0b001 => Some(InsnKind::DataProc),
            _ => None,
        },
        _ => None,
    }
}

/// Decode floating-point immediate: FMOV (immediate).
fn decode_fp_imm(word: u32) -> Option<InsnKind> {
    // Bits[31:24] == 0x1E, bit[21] == 1, bits[12:10] == 0b100, bits[9:5] == 0b00000
    if (word >> 24) != 0x1E || ((word >> 21) & 1) != 1 {
        return None;
    }
    let type_bits = (word >> 22) & 0x3;
    if type_bits > 1 {
        return None;
    }
    if ((word >> 10) & 0x7) != 0b100 {
        return None;
    }
    if ((word >> 5) & 0x1F) != 0 {
        return None;
    }

    Some(InsnKind::DataProc)
}

/// Decode floating-point compare (FCMP/FCMPE) and conditional compare (FCCMP/FCCMPE).
fn decode_fp_compare(word: u32) -> Option<InsnKind> {
    // Bits[31:24] == 0x1E, bit[21] == 1
    if (word >> 24) != 0x1E || ((word >> 21) & 1) != 1 {
        return None;
    }
    let type_bits = (word >> 22) & 0x3;
    if type_bits > 1 {
        return None;
    }

    // FCMP / FCMPE: bits[15:10] == 0b001000, bits[2:0] == 0b000
    if ((word >> 10) & 0x3F) == 0b001000 && (word & 0x7) == 0 {
        let is_zero = ((word >> 3) & 1) == 1;
        let rm = (word >> 16) & 0x1F;
        // If compare against zero, Rm must be 0b00000
        if is_zero && rm != 0 {
            return None;
        }
        return Some(InsnKind::DataProc);
    }

    // FCCMP / FCCMPE: bits[11:10] == 0b01, bit[4] == 0
    if ((word >> 10) & 0x3) == 0b01 && ((word >> 4) & 1) == 0 {
        return Some(InsnKind::DataProc);
    }

    None
}

/// Decode floating-point conditional select: FCSEL.
fn decode_fp_cond_select(word: u32) -> Option<InsnKind> {
    // Bits[31:24] == 0x1E, bit[21] == 1, bits[11:10] == 0b11
    if (word >> 24) != 0x1E || ((word >> 21) & 1) != 1 {
        return None;
    }
    let type_bits = (word >> 22) & 0x3;
    if type_bits > 1 {
        return None;
    }
    if ((word >> 10) & 0x3) != 0b11 {
        return None;
    }

    Some(InsnKind::DataProc)
}

/// Decode floating-point data-processing (1 source):
/// FMOV, FABS, FNEG, FSQRT, FCVT, FRINTA, FRINTN, FRINTP, FRINTM, FRINTZ, FRINTI, FRINTX.
fn decode_fp_data_proc_1source(word: u32) -> Option<InsnKind> {
    // Bits[31:24] == 0x1E, bit[21] == 1, bits[14:10] == 0b10000
    if (word >> 24) != 0x1E || ((word >> 21) & 1) != 1 {
        return None;
    }
    let type_bits = (word >> 22) & 0x3;
    // T782 B17: type 2 is unallocated in this class; type 3 (H
    // source) is valid ONLY for FCVT (opcode 0b000100) — H-form
    // FRINT/FSQRT/FABS are unallocated.
    if type_bits == 2 {
        return None;
    }
    if ((word >> 10) & 0x1F) != 0b10000 {
        return None;
    }

    let opcode = (word >> 15) & 0x3F;
    // Bit15 is the dest-size bit (0 = S dest, 1 = D dest), so
    // H->S is opcode 0b000100 and H->D is 0b000101.
    if type_bits == 3 && opcode != 0b000100 && opcode != 0b000101 {
        return None;
    }
    match opcode {
        0b000000 => Some(InsnKind::DataProc), // FMOV (register)
        0b000001 => Some(InsnKind::DataProc), // FABS
        0b000010 => Some(InsnKind::DataProc), // FNEG
        0b000011 => Some(InsnKind::DataProc), // FSQRT
        0b000100 => Some(InsnKind::DataProc), // FCVT (single <-> double)
        0b000101 | 0b000111 => Some(InsnKind::DataProc), // FCVT (half precision)
        0b001000 => Some(InsnKind::DataProc), // FRINTN
        0b001001 => Some(InsnKind::DataProc), // FRINTP
        0b001010 => Some(InsnKind::DataProc), // FRINTM
        0b001011 => Some(InsnKind::DataProc), // FRINTZ
        0b001100 => Some(InsnKind::DataProc), // FRINTA
        0b001110 => Some(InsnKind::DataProc), // FRINTX
        0b001111 => Some(InsnKind::DataProc), // FRINTI
        _ => None,
    }
}

/// Decode floating-point data-processing (2 sources):
/// FADD, FSUB, FMUL, FDIV, FMAX, FMIN, FMAXNM, FMINNM, FNMUL.
fn decode_fp_data_proc_2source(word: u32) -> Option<InsnKind> {
    // Bits[31:24] == 0x1E, bit[21] == 1, bits[11:10] == 0b10
    if (word >> 24) != 0x1E || ((word >> 21) & 1) != 1 {
        return None;
    }
    let type_bits = (word >> 22) & 0x3;
    if type_bits > 1 {
        return None;
    }
    if ((word >> 10) & 0x3) != 0b10 {
        return None;
    }

    let opcode = (word >> 12) & 0xF;
    match opcode {
        0b0000 => Some(InsnKind::DataProc), // FMUL
        0b0001 => Some(InsnKind::DataProc), // FDIV
        0b0010 => Some(InsnKind::DataProc), // FADD
        0b0011 => Some(InsnKind::DataProc), // FSUB
        0b0100 => Some(InsnKind::DataProc), // FMAX
        0b0101 => Some(InsnKind::DataProc), // FMIN
        0b0110 => Some(InsnKind::DataProc), // FMAXNM
        0b0111 => Some(InsnKind::DataProc), // FMINNM
        0b1000 => Some(InsnKind::DataProc), // FNMUL
        _ => None,
    }
}

/// Decode floating-point data-processing (3 sources):
/// FMADD, FMSUB, FNMADD, FNMSUB.
fn decode_fp_data_proc_3source(word: u32) -> Option<InsnKind> {
    // Bits[31:24] == 0x1F
    if (word >> 24) != 0x1F {
        return None;
    }
    let type_bits = (word >> 22) & 0x3;
    if type_bits > 1 {
        return None;
    }

    Some(InsnKind::DataProc)
}

/// Decode FABD (scalar): Rd = |Rn - Rm|.
/// Top byte 0x7E, bit21 == 1, type bits[23:22] 10 (S) / 11 (D),
/// opcode bits[15:10] == 110101. CORRECTED 2026-12-02: the opcode
/// is 6 bits, not 4+2 — bits[11:10] are 01 here, not 10 (the FP
/// 2-source value); the first draft used opcode 1101 + bits[11:10]
/// 10 and missed every FABD word (found by the failing
/// t782b16_fabd_scalar_is_data_proc test). The 6-bit opcode pins
/// the cell against its 0x7E neighbours (assembler-verified: NEG
/// 101110, CMEQ 100011, FCMGT 111001, ABS 101110 at top byte 0x5E).
fn decode_fabd_scalar(word: u32) -> Option<InsnKind> {
    if (word >> 24) != 0x7E || ((word >> 21) & 1) != 1 {
        return None;
    }
    let type_bits = (word >> 22) & 0x3;
    if type_bits < 0b10 {
        return None;
    }
    if ((word >> 10) & 0x3F) != 0b110101 {
        return None;
    }
    Some(InsnKind::DataProc)
}

// T782 B17: AdvSIMD three-register-same / two-register-misc
// vector batch (0x0E class, bit31==0, bits[28:24]==01110).
// Mirrors the u12 fp_simd_3reg arms exactly: FRINT / FSQRT /
// FRECPE / FCVTNU/NS (two-reg-misc, b10==0, Rm==1), the FP
// three-same extension (FABD/FMAX/FMIN/FMLA/FMLS/FRECPS,
// b10==1), and the INT three-same / narrowing / widening
// family. Deferred words stay Illegal: no opc5 0x1C (PMULL),
// no crypto/LSE/MTE patterns. The (U=1, 0x1A) arm also claims
// FADDP-vector (bit23=0) as family completion — the fast path
// already implements it.
fn decode_simd_3reg_vec(word: u32) -> Option<InsnKind> {
    if (word & 0x8000_0000) != 0 || (word >> 24) & 0x1F != 0x0E {
        return None;
    }
    let q = (word >> 30) & 1 == 1;
    let u = (word >> 29) & 1;
    let size = (word >> 22) & 0x3;
    let b21 = (word >> 21) & 1 == 1;
    let rm = (word >> 16) & 0x1F;
    let opc5 = (word >> 11) & 0x1F;
    let b10 = (word >> 10) & 1 == 1;
    if !b21 {
        return None;
    }
    // --- two-reg-misc FP (b10==0, Rm==1) ---
    if !b10 && rm == 1 {
        // FRINT: opc5 0x11/0x13. (U=1, bit23=1, bit12=0) is
        // unallocated; .1d (size 3, Q=0) is undefined.
        if opc5 == 0x11 || opc5 == 0x13 {
            let bit23 = (word >> 23) & 1;
            let bit12 = (opc5 >> 1) & 1;
            if u == 1 && bit23 == 1 && bit12 == 0 {
                return None;
            }
            if size == 3 && !q {
                return None;
            }
            return Some(InsnKind::DataProc);
        }
        // FSQRT (U=1, 0x1F) / FRECPE (U=0, 0x1B), size 2/3.
        if (u == 1 && opc5 == 0x1F) || (u == 0 && opc5 == 0x1B) {
            if size != 2 && size != 3 {
                return None;
            }
            if size == 3 && !q {
                return None;
            }
            return Some(InsnKind::DataProc);
        }
        // FCVTNU (U=1) / FCVTNS (U=0), opc5 0x15, size<=1.
        if opc5 == 0x15 {
            if size > 1 {
                return None;
            }
            if size == 1 && !q {
                return None;
            }
            return Some(InsnKind::DataProc);
        }
        // opc5 is not a two-reg-misc FP op: fall through to the
        // narrowing/widening check below (Rm==1 is a legal source
        // register there, e.g. ADDHN with Rm==v1).
    }
    // --- FP three-same extension + INT three-same (b10==1) ---
    if b10 {
        if (u == 0 && (opc5 == 0x1E || opc5 == 0x19 || opc5 == 0x1F))
            || (u == 1 && opc5 == 0x1A)
        {
            // FABD (U=1, 0x1A, bit23=1), FMAX/FMIN (0, 0x1E),
            // FMLA/FMLS (0, 0x19), FRECPS (0, 0x1F, bit23=0).
            // (U=0, 0x1F, bit23=1) is unallocated.
            let bit23 = (word >> 23) & 1;
            if u == 0 && opc5 == 0x1F && bit23 == 1 {
                return None;
            }
            return Some(InsnKind::DataProc);
        }
        // INT three-same slots.
        let int3 = match (u, opc5) {
            (0, 0x01) | (0, 0x05) => true, // SQADD / SQSUB
            (1, 0x01) => true,             // UQADD
            (0, 0x02) | (1, 0x02) => true, // SRHADD / URHADD
            (1, 0x00) => true,             // UHADD
            (0, 0x04) | (1, 0x04) => true, // SHSUB / UHSUB
            (0, 0x08) => true,             // SSHL
            (0, 0x0E) | (1, 0x0E) => true, // SABD / UABD
            (0, 0x0F) => true,             // SABA
            (0, 0x16) | (1, 0x16) => true, // SQDMULH / SQRDMULH
            (1, 0x12) => true,             // MLS
            (0, 0x14) | (0, 0x15) => true, // SMAXP / SMINP
            _ => false,
        };
        if int3 {
            if size == 3 && !q {
                return None; // .1d undefined
            }
            // SQDMULH/SQRDMULH are 16/32-bit only.
            if opc5 == 0x16 && (size == 0 || size == 3) {
                return None;
            }
            return Some(InsnKind::DataProc);
        }
        return None;
    }
    // --- narrowing / widening (b10==0) ---
    // ADDHN/RADDHN/SUBHN/RSUBHN (opc5 0x08/0x0C), UADDL (U=1,
    // 0x00), SMLSL/UMLSL (0x14), SSUBW/USUBW (0x06); all size<=2.
    let narrow_wide = match (u, opc5) {
        (0, 0x08) | (1, 0x08) | (0, 0x0C) | (1, 0x0C) => size <= 2,
        (1, 0x00) => size <= 2,
        (_, 0x14) | (_, 0x06) => size <= 2,
        _ => false,
    };
    if narrow_wide {
        return Some(InsnKind::DataProc);
    }
    None
}

// T782 B17: AdvSIMD vector by-element (0x0F class, b10==0).
// Mirrors the u12 fp_byelem arms exactly: FMUL (U0, 9), FMLA
// (U0, 1), MUL (U0, 8), MLA (U1, 0), UMLAL (U1, 2), UMULL
// (U1, 10), SQDMULH (U0, 12), SQRDMULH (U0, 13). Size rules:
// long ops size 2 only; H size 1 (Rm bits[19:16] only); S/D
// size 2/3 (Rm 5 bits); size 3 integer is unallocated; D index
// is H only (L must be 0); .1d (size 3, Q=0) has no form.
fn decode_simd_byelem(word: u32) -> Option<InsnKind> {
    if (word & 0x8000_0000) != 0 || (word >> 24) & 0x1F != 0x0F {
        return None;
    }
    let q = (word >> 30) & 1 == 1;
    let u = (word >> 29) & 1 == 1;
    let size = (word >> 22) & 0x3;
    let l = (word >> 21) & 1 == 1;
    let opcode = (word >> 12) & 0xF;
    let b10 = (word >> 10) & 1 == 1;
    if b10 {
        return None;
    }
    let is_fp = matches!((u, opcode), (false, 9) | (false, 1));
    let is_long = matches!((u, opcode), (true, 2) | (true, 10));
    let known = is_fp
        || is_long
        || matches!(
            (u, opcode),
            (false, 8) | (true, 0) | (false, 12) | (false, 13)
        );
    if !known {
        return None;
    }
    if is_long {
        if size != 2 {
            return None;
        }
    } else if size == 1 {
        // H: valid (Rm is bits[19:16] only in the fast path).
    } else if size == 2 {
        // S: valid.
    } else if size == 3 && is_fp {
        if l {
            return None; // D index is H only; L must be 0
        }
    } else {
        return None; // size 0, or size 3 integer (unallocated)
    }
    if size == 3 && !q {
        return None; // .1d has no valid vector form
    }
    Some(InsnKind::DataProc)
}

// T782 B17: AdvSIMD shift-by-immediate (0x0F class, b10==1).
// Mirrors the u12 fp_shift_imm B17 arms exactly: SRSHR/URSHR
// (opc5 0x04), SRSRA/URSRA (0x06), RSHRN (0, 0x11), SQRSHRN
// (0, 0x13), SQRSHRUN (1, 0x11), SQSHRUN (1, 0x10). The shift
// range (1..=esz, from immh/immb) is validated exactly as in
// the fast path, so a word U1 claims always executes there.
// Narrowing arms need esz<=32 (immh<=7). immh==0 is the
// modified-immediate class, declined here.
fn decode_simd_shift_imm(word: u32) -> Option<InsnKind> {
    if (word & 0x8000_0000) != 0 || (word >> 24) & 0x1F != 0x0F {
        return None;
    }
    let u = (word >> 29) & 1;
    let immh = (word >> 19) & 0xF;
    let immb = (word >> 16) & 0x7;
    let opc5 = (word >> 11) & 0x1F;
    let b10 = (word >> 10) & 1 == 1;
    if !b10 || immh == 0 {
        return None;
    }
    // esz from immh: 1->8, 2/3->16, 4..7->32, 8..15->64.
    let esz: u32 = if immh == 1 {
        8
    } else if immh <= 3 {
        16
    } else if immh <= 7 {
        32
    } else {
        64
    };
    let imm = ((immh << 3) | immb) as i32;
    let shift = 2 * esz as i32 - imm;
    if shift < 1 || shift as u32 > esz {
        return None;
    }
    match (u, opc5) {
        (0, 0x04) | (1, 0x04) => Some(InsnKind::DataProc), // SRSHR / URSHR
        (0, 0x06) | (1, 0x06) => Some(InsnKind::DataProc), // SRSRA / URSRA
        (0, 0x11) | (0, 0x13) | (1, 0x11) | (1, 0x10) => {
            // RSHRN / SQRSHRN / SQRSHRUN / SQSHRUN: narrowing,
            // dest esz must be <=32.
            if esz > 32 {
                None
            } else {
                Some(InsnKind::DataProc)
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_fmov_imm() {
        assert_eq!(decode(0x1E2E_1000), Some(InsnKind::DataProc)); // FMOV S0, #1.0
        assert_eq!(decode(0x1E6E_1000), Some(InsnKind::DataProc)); // FMOV D0, #1.0
    }

    #[test]
    fn test_decode_fmov_reg() {
        assert_eq!(decode(0x1E20_4020), Some(InsnKind::DataProc)); // FMOV S0, S1
        assert_eq!(decode(0x1E60_4020), Some(InsnKind::DataProc)); // FMOV D0, D1
        assert_eq!(decode(0x1E26_0020), Some(InsnKind::DataProc)); // FMOV W0, S1
        assert_eq!(decode(0x9E66_0020), Some(InsnKind::DataProc)); // FMOV X0, D1
        assert_eq!(decode(0x1E27_0020), Some(InsnKind::DataProc)); // FMOV S0, W1
        assert_eq!(decode(0x9E67_0020), Some(InsnKind::DataProc)); // FMOV D0, X1
    }

    #[test]
    fn test_decode_fadd_fsub() {
        assert_eq!(decode(0x1E22_2820), Some(InsnKind::DataProc)); // FADD S0, S1, S2
        assert_eq!(decode(0x1E62_2820), Some(InsnKind::DataProc)); // FADD D0, D1, D2
        assert_eq!(decode(0x1E22_3820), Some(InsnKind::DataProc)); // FSUB S0, S1, S2
        assert_eq!(decode(0x1E62_3820), Some(InsnKind::DataProc)); // FSUB D0, D1, D2
    }

    #[test]
    fn test_decode_fabd_scalar() {
        // T782 Build 16: FABD (scalar), assembler-verified words.
        assert_eq!(decode(0x7EA1_D400), Some(InsnKind::DataProc)); // FABD S0, S0, S1 (halt word)
        assert_eq!(decode(0x7EE1_D400), Some(InsnKind::DataProc)); // FABD D0, D0, D1
        assert_eq!(decode(0x7EA2_D420), Some(InsnKind::DataProc)); // FABD S0, S1, S2
        assert_eq!(decode(0x7EE2_D420), Some(InsnKind::DataProc)); // FABD D0, D1, D2
        assert_eq!(decode(0x7EE5_D483), Some(InsnKind::DataProc)); // FABD D3, D4, D5
        assert_eq!(decode(0x7EAC_D56A), Some(InsnKind::DataProc)); // FABD S10, S11, S12
        // Negatives: type 00/01 (no H form / unallocated), opcode
        // != 1101 (FCMGT 1110, CMEQ 1000, NEG 1011), bit21 == 0.
        assert_eq!(decode(0x7E21_D400), None); // type 00
        assert_eq!(decode(0x7E61_D400), None); // type 01
        assert_eq!(decode(0x7EE1_E400), None); // FCMGT D0, D0, D1
        assert_eq!(decode(0x7EE1_8C00), None); // CMEQ D0, D0, D1
        assert_eq!(decode(0x7EE0_B800), None); // NEG D0, D0
        assert_eq!(decode(0x7E81_D400), None); // bit21 == 0
        assert_eq!(decode(0x7EA1_D800), None); // FRSQRTE S0, S0 (opcode 110110) — real insn, not FABD
    }

    #[test]
    fn t782b18_fp_ldr_literal_classify() {
        // T782 Build 18: FP LDR literal (S/D/Q) — the B18 sweep
        // matrix (family-matrix-words.txt, 72 words, each
        // probe-proven D4 u1-illegal on the B17b decoders).
        // opc 00 = S, 01 = D, 10 = Q; every Rt, every imm19.
        for w in [
            0x1c000000, 0x1c000020, 0x1c0008e0, 0x1c7fffe0, 0x1cffffe0, 0x1cff8000, 0x1cff7fe0, 0x1c800000,
            0x1c000008, 0x1c000028, 0x1c0008e8, 0x1c7fffe8, 0x1cffffe8, 0x1cff8008, 0x1cff7fe8, 0x1c800008,
            0x1c00001f, 0x1c00003f, 0x1c0008ff, 0x1c7fffff, 0x1cffffff, 0x1cff801f, 0x1cff7fff, 0x1c80001f,
            0x5c000000, 0x5c000020, 0x5c0008e0, 0x5c7fffe0, 0x5cffffe0, 0x5cff8000, 0x5cff7fe0, 0x5c800000,
            0x5c000008, 0x5c000028, 0x5c0008e8, 0x5c7fffe8, 0x5cffffe8, 0x5cff8008, 0x5cff7fe8, 0x5c800008,
            0x5c00001f, 0x5c00003f, 0x5c0008ff, 0x5c7fffff, 0x5cffffff, 0x5cff801f, 0x5cff7fff, 0x5c80001f,
            0x9c000000, 0x9c000020, 0x9c0008e0, 0x9c7fffe0, 0x9cffffe0, 0x9cff8000, 0x9cff7fe0, 0x9c800000,
            0x9c000008, 0x9c000028, 0x9c0008e8, 0x9c7fffe8, 0x9cffffe8, 0x9cff8008, 0x9cff7fe8, 0x9c800008,
            0x9c00001f, 0x9c00003f, 0x9c0008ff, 0x9c7fffff, 0x9cffffff, 0x9cff801f, 0x9cff7fff, 0x9c80001f,
        ] {
            assert_eq!(decode(w), Some(InsnKind::LoadStore), "0x{w:08X} must classify");
        }
        // Wall-word field proof: 0x1C0008E8 is ldr s8, 0x11c
        // (opc 00 = S, Rt 8, imm19 0x47, offset 0x47*4 = 0x11c).
        let w = 0x1C00_08E8u32;
        assert_eq!((w >> 30) & 0x3, 0b00); // S
        assert_eq!(w & 0x1F, 8); // Rt 8
        let imm19 = ((w >> 5) & 0x7FFFF) as i32;
        assert_eq!(imm19, 0x47);
        assert_eq!(((imm19 << 13) >> 13) * 4, 0x11c); // sign-extended offset
        // opc 11 is unallocated: stays Illegal, never fake-decoded
        // (sweep negative controls dc000000 / dc000020).
        assert_eq!(decode(0xDC00_0000), None);
        assert_eq!(decode(0xDC00_0020), None);
        // Neighbour check: the GP LDR literal form is ldst's, not
        // this arm's — it must not classify here.
        assert_eq!(decode(0x5800_0040), None); // ldr x0, [pc, #8]
    }

    #[test]
    fn t782b17_vector_classify() {
        // T782 B17: one assembler-verified word per new U1 slot
        // (same hex as the u12 tests). FRINT modes first.
        for w in [
            0x0E21_9842, // frintm v2.2s (the wall word)
            0x0EA1_8863, // frintp v3.2s
            0x2E21_8884, // frinta v4.2s
            0x0E21_88A5, // frintn v5.2s
            0x0EA1_98C6, // frintz v6.2s
            0x6E61_98E7, // frintx v7.2d
            0x6EA1_9908, // frinti v8.4s
            0x6EA1_F820, // fsqrt v0.4s
            0x4EA1_D820, // frecpe v0.4s
            0x6E21_A820, // fcvtnu v0.4s
            0x4E21_A820, // fcvtns v0.4s
            0x6EA2_D420, // fabd v0.4s
            0x4E22_F420, // fmax v0.4s
            0x4EA2_F420, // fmin v0.4s
            0x4E22_CC20, // fmla v0.4s
            0x4EA2_CC20, // fmls v0.4s
            0x4E22_FC20, // frecps v0.4s
            0x4E22_0C20, // sqadd v0.16b
            0x4E22_2C20, // sqsub v0.16b
            0x6E22_0C20, // uqadd v0.16b
            0x4E62_1420, // srhadd v0.8h
            0x2E22_1420, // urhadd v0.8b
            0x6E62_0420, // uhadd v0.8h
            0x4EA2_2420, // shsub v0.4s
            0x2E22_2420, // uhsub v0.8b
            0x4E62_7420, // sabd v0.8h
            0x2E22_7420, // uabd v0.8b
            0x4EA2_7C20, // saba v0.4s
            0x4EA2_4420, // sshl v0.4s
            0x4E62_B420, // sqdmulh v0.8h
            0x6E62_B420, // sqrdmulh v0.8h
            0x6E62_9420, // mls v0.8h
            0x4EA2_A420, // smaxp v0.4s
            0x4EA2_AC20, // sminp v0.4s
            0x0E22_4020, // addhn v0.8b
            0x4E22_4020, // addhn2 v0.16b
            0x0E22_6020, // subhn v0.8b
            0x2E22_4020, // raddhn v0.8b
            0x2E22_6020, // rsubhn v0.8b
            0x2E22_0020, // uaddl v0.8h
            0x6E22_0020, // uaddl2 v0.8h
            0x4E62_A020, // smlsl2 v0.4s
            0x6E62_A020, // umlsl2 v0.4s
            0x0EA2_3020, // ssubw v0.2d
            0x2EA2_3020, // usubw v0.2d
            0x4F42_8820, // mul v0.8h, v2.h[4]
            0x6F52_0820, // mla v0.8h, v2.h[5]
            0x4F82_1020, // fmla v0.4s, v2.s[0]
            0x4F42_C020, // sqdmulh v0.8h, v2.h[0]
            0x4F82_D020, // sqrdmulh v0.4s, v2.s[0]
            0x2F82_A020, // umull v0.2d, v2.s[0]
            0x6F82_A020, // umull2 v0.2d, v2.s[0]
            0x2F82_2020, // umlal v0.2d, v2.s[0]
            0x6F82_2020, // umlal2 v0.2d, v2.s[0]
            0x4FA2_9020, // fmul v0.4s, v2.s[1]
            0x4F82_9820, // fmul v0.4s, v2.s[2]
            0x4FA2_8020, // mul v0.4s, v2.s[1]
            0x4F82_C020, // sqdmulh v0.4s, v2.s[0]
            0x4F42_D020, // sqrdmulh v0.8h, v2.h[0]
            0x4F0F_2420, // srshr v0.16b, #1
            0x6F1F_2420, // urshr v0.8h, #1
            0x4F1F_3420, // srsra v0.8h, #1
            0x6F1F_3420, // ursra v0.8h, #1
            0x0F0F_8C20, // rshrn v0.8b, #1
            0x0F0F_9C20, // sqrshrn v0.8b, #1
            0x4F0F_9C20, // sqrshrn2 v0.16b, #1
            0x2F0F_8C20, // sqrshrun v0.8b, #1
            0x2F0F_8420, // sqshrun v0.8b, #1
            0x1EE2_4022, // fcvt s2, h1 (FP16 source)
            0x1EE2_C022, // fcvt d2, h1 (FP16 source)
        ] {
            assert_eq!(decode(w), Some(InsnKind::DataProc), "0x{w:08X} must classify");
        }
        // Negatives: deferred words stay Illegal, never fake-decoded.
        assert_eq!(decode(0x0EE2_E000), None); // PMULL (crypto, deferred)
        assert_eq!(decode(0x4E28_6800), None); // AES (crypto, deferred)
        assert_eq!(decode(0x2EA1_8863), None); // FRINT (U=1, bit23=1, bit12=0) unallocated
        assert_eq!(decode(0x4EA2_FC20), None); // FRECPS with bit23=1 unallocated
        assert_eq!(decode(0x1EE5_4022), None); // H source with FRINTM opcode (0b001010), not FCVT
    }

    #[test]
    fn test_decode_fmul_fdiv() {
        assert_eq!(decode(0x1E22_0820), Some(InsnKind::DataProc)); // FMUL S0, S1, S2
        assert_eq!(decode(0x1E62_0820), Some(InsnKind::DataProc)); // FMUL D0, D1, D2
        assert_eq!(decode(0x1E22_1820), Some(InsnKind::DataProc)); // FDIV S0, S1, S2
        assert_eq!(decode(0x1E62_1820), Some(InsnKind::DataProc)); // FDIV D0, D1, D2
    }

    #[test]
    fn test_decode_simd_pair_q() {
        // Track T631: the wall word itself — LDP Q0, Q1, [X0].
        assert_eq!(decode(0xad40_0400), Some(InsnKind::LoadStore));
        // STP Q0, Q1, [X0] (L bit cleared).
        assert_eq!(decode(0xad00_0400), Some(InsnKind::LoadStore));
        // Pre-index LDP Q2, Q3, [X1, #32]! (imm7=2, idx=11).
        assert_eq!(decode(0xadc1_0c22), Some(InsnKind::LoadStore));
        // Post-index LDNP Q0, Q1, [X0] (idx=00, non-temporal form still Q).
        assert_eq!(decode(0xac40_0400), Some(InsnKind::LoadStore));
    }

    #[test]
    fn test_decode_simd_pair_sd_stays_illegal() {
        // LDP D0, D1, [X0] (opc 01) and LDP S0, S1, [X0] (opc 00): no
        // S/D register file exists, so these stay Illegal (None).
        assert_eq!(decode(0x6d40_0400), None);
        assert_eq!(decode(0x2d40_0400), None);
    }

    #[test]
    fn test_decode_fcmp_fccmp() {
        assert_eq!(decode(0x1E21_2000), Some(InsnKind::DataProc)); // FCMP S0, S1
        assert_eq!(decode(0x1E61_2000), Some(InsnKind::DataProc)); // FCMP D0, D1
        assert_eq!(decode(0x1E20_2008), Some(InsnKind::DataProc)); // FCMP S0, #0.0
        assert_eq!(decode(0x1E60_2008), Some(InsnKind::DataProc)); // FCMP D0, #0.0
        assert_eq!(decode(0x1E21_0400), Some(InsnKind::DataProc)); // FCCMP S0, S1, #0, EQ
        assert_eq!(decode(0x1E61_140F), Some(InsnKind::DataProc)); // FCCMP D0, D1, #15, NE
    }

    #[test]
    fn test_decode_scvtf_ucvtf() {
        assert_eq!(decode(0x1E22_0020), Some(InsnKind::DataProc)); // SCVTF S0, W1
        assert_eq!(decode(0x9E62_0020), Some(InsnKind::DataProc)); // SCVTF D0, X1
        assert_eq!(decode(0x9E22_0020), Some(InsnKind::DataProc)); // SCVTF S0, X1
        assert_eq!(decode(0x1E62_0020), Some(InsnKind::DataProc)); // SCVTF D0, W1
        assert_eq!(decode(0x1E23_0020), Some(InsnKind::DataProc)); // UCVTF S0, W1
        assert_eq!(decode(0x9E63_0020), Some(InsnKind::DataProc)); // UCVTF D0, X1
    }

    #[test]
    fn test_decode_fcvtzs_fcvtzu() {
        assert_eq!(decode(0x1E38_0020), Some(InsnKind::DataProc)); // FCVTZS W0, S1
        assert_eq!(decode(0x9E78_0020), Some(InsnKind::DataProc)); // FCVTZS X0, D1
        assert_eq!(decode(0x1E78_0020), Some(InsnKind::DataProc)); // FCVTZS W0, D1
        assert_eq!(decode(0x9E38_0020), Some(InsnKind::DataProc)); // FCVTZS X0, S1
        assert_eq!(decode(0x1E39_0020), Some(InsnKind::DataProc)); // FCVTZU W0, S1
        assert_eq!(decode(0x9E79_0020), Some(InsnKind::DataProc)); // FCVTZU X0, D1
    }

    #[test]
    fn test_decode_frinta() {
        assert_eq!(decode(0x1E26_4020), Some(InsnKind::DataProc)); // FRINTA S0, S1
        assert_eq!(decode(0x1E66_4020), Some(InsnKind::DataProc)); // FRINTA D0, D1
    }

    #[test]
    fn test_decode_fcsel() {
        assert_eq!(decode(0x1E22_0C20), Some(InsnKind::DataProc)); // FCSEL S0, S1, S2, EQ
        assert_eq!(decode(0x1E62_1C20), Some(InsnKind::DataProc)); // FCSEL D0, D1, D2, NE
    }

    #[test]
    fn test_decode_fma() {
        assert_eq!(decode(0x1F02_0C20), Some(InsnKind::DataProc)); // FMADD S0, S1, S2, S3
        assert_eq!(decode(0x1F42_0C20), Some(InsnKind::DataProc)); // FMADD D0, D1, D2, D3
        assert_eq!(decode(0x1F02_8C20), Some(InsnKind::DataProc)); // FMSUB S0, S1, S2, S3
        assert_eq!(decode(0x1F42_8C20), Some(InsnKind::DataProc)); // FMSUB D0, D1, D2, D3
        assert_eq!(decode(0x1F22_0C20), Some(InsnKind::DataProc)); // FNMADD S0, S1, S2, S3
        assert_eq!(decode(0x1F62_0C20), Some(InsnKind::DataProc)); // FNMADD D0, D1, D2, D3
        assert_eq!(decode(0x1F22_8C20), Some(InsnKind::DataProc)); // FNMSUB S0, S1, S2, S3
        assert_eq!(decode(0x1F62_8C20), Some(InsnKind::DataProc)); // FNMSUB D0, D1, D2, D3
    }

    #[test]
    fn test_qemu_verified_vectors() {
        // QEMU-differential verified exact instruction words:
        // SCVTF S0, W1 (W1=42 => S0=0x42280000)
        assert_eq!(decode(0x1E22_0020), Some(InsnKind::DataProc));
        // SCVTF D0, X1 (X1=-100 => D0=0xC059000000000000)
        assert_eq!(decode(0x9E62_0020), Some(InsnKind::DataProc));
        // UCVTF S0, W1 (W1=0xB2D05E00 => S0=0x4F32D05E)
        assert_eq!(decode(0x1E23_0020), Some(InsnKind::DataProc));
        // UCVTF D0, X1 (X1=1<<63 => D0=0x43E0000000000000)
        assert_eq!(decode(0x9E63_0020), Some(InsnKind::DataProc));
        // FCVTZS X2, D1 (D1=42.75 => X2=42)
        assert_eq!(decode(0x9E78_0022), Some(InsnKind::DataProc));
        // FCVTZS W2, S1 (S1=-5.9 => W2=-5 = 0xFFFFFFFB)
        assert_eq!(decode(0x1E38_0022), Some(InsnKind::DataProc));
        // FCVTZU X2, D1 (D1=100.9 => X2=100)
        assert_eq!(decode(0x9E79_0022), Some(InsnKind::DataProc));
        // FMOV S0, #1.0 (S0=0x3F800000)
        assert_eq!(decode(0x1E2E_1000), Some(InsnKind::DataProc));
        // FMOV D0, #1.0 (D0=0x3FF0000000000000)
        assert_eq!(decode(0x1E6E_1000), Some(InsnKind::DataProc));
        // FMOV D0, #31.0 (D0=0x403F000000000000)
        assert_eq!(decode(0x1E6F_1000), Some(InsnKind::DataProc));
        // FADD D0, D1, D2 (1.5 + 2.5 = 4.0 = 0x4010000000000000)
        assert_eq!(decode(0x1E62_2820), Some(InsnKind::DataProc));
        // FSUB S0, S1, S2 (5.0 - 2.0 = 3.0 = 0x40400000)
        assert_eq!(decode(0x1E22_3820), Some(InsnKind::DataProc));
        // FMUL D0, D1, D2 (3.0 * 7.0 = 21.0 = 0x4035000000000000)
        assert_eq!(decode(0x1E62_0820), Some(InsnKind::DataProc));
        // FDIV S0, S1, S2 (10.0 / 4.0 = 2.5 = 0x40200000)
        assert_eq!(decode(0x1E22_1820), Some(InsnKind::DataProc));
        // FCMP D0, D1 (1.0 vs 2.0 => NZCV=0x8)
        assert_eq!(decode(0x1E61_2000), Some(InsnKind::DataProc));
        // FCMP D0, #0.0 (3.0 vs 0.0 => NZCV=0x2)
        assert_eq!(decode(0x1E60_2008), Some(InsnKind::DataProc));
        // FRINTA D0, D1 (2.5 => 3.0 = 0x4008000000000000)
        assert_eq!(decode(0x1E66_4020), Some(InsnKind::DataProc));
    }
}
