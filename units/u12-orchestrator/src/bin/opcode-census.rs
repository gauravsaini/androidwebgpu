//! Opcode census (T782 Step 1c): feed every executable word of ELF
//! binaries through the REAL u12-orchestrator decoder and print a ranked
//! histogram of unimplemented instruction families.
//!
//! Method: one reused Orchestrator, MMU off (identity map), PC at a
//! scratch code page; per word, seed GP regs to scratch RAM, SP to a
//! valid stack, step once, record Continue (implemented) vs
//! Halted(IllegalInstruction) (unimplemented). BRK/HLT words count as
//! guest traps without stepping. A halt is per-word state: `clear_halt`
//! re-arms the orchestrator for the next word.
//!
//! Family labels for halted words come from `best_effort_classify` plus
//! a finer AdvSIMD/FP sub-classifier in this file (census-only; it does
//! NOT feed the emulator decoder, so it cannot mis-execute anything).
//! Caveats: a faulting-but-implemented memory access (wild address)
//! still steps to Continue (exception delivered), so it counts as
//! implemented; a load/store whose fault path itself halts would be a
//! rare false positive in the load/store family. Counts are occurrence
//! counts in .text, not dynamic execution counts.
//!
//! Usage: opcode-census [--out FILE] <elf> [<elf> ...]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::process::ExitCode;

use u12_orchestrator::{
    best_effort_classify, is_guest_trap_word, HaltReason, Orchestrator, StepOutcome, RAM_BASE,
};

const CODE: u64 = RAM_BASE + 0x1000;
const USP: u64 = RAM_BASE + 0x8000;
const SCRATCH: u64 = RAM_BASE + 0x9000;

struct TextChunk {
    section: String,
    words: Vec<u32>,
}

fn rd16(data: &[u8], off: usize) -> Result<u16, String> {
    data.get(off..off + 2)
        .ok_or_else(|| format!("oob read @{off:#x}"))
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
}

fn rd32(data: &[u8], off: usize) -> Result<u32, String> {
    data.get(off..off + 4)
        .ok_or_else(|| format!("oob read @{off:#x}"))
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn rd64(data: &[u8], off: usize) -> Result<u64, String> {
    data.get(off..off + 8)
        .ok_or_else(|| format!("oob read @{off:#x}"))
        .map(|b| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
}

fn read_cstr(data: &[u8], off: usize) -> String {
    let mut end = off;
    while end < data.len() && data[end] != 0 {
        end += 1;
    }
    String::from_utf8_lossy(data.get(off..end).unwrap_or(b"")).into_owned()
}

fn words_of(data: &[u8], off: usize, size: usize) -> Result<Vec<u32>, String> {
    let bytes = data
        .get(off..off + size)
        .ok_or_else(|| format!("oob section @{off:#x}+{size:#x}"))?;
    Ok(bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect())
}

/// Executable sections of one ELF: SHT_PROGBITS with SHF_EXECINSTR by
/// section header, falling back to PT_LOAD segments with PF_X.
fn elf_text_chunks(path: &str) -> Result<Vec<TextChunk>, String> {
    let data = fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    if data.len() < 64 || &data[0..4] != b"\x7fELF" {
        return Err(format!("{path}: not ELF"));
    }
    if data[4] != 2 || data[5] != 1 {
        return Err(format!("{path}: not 64-bit LE ELF"));
    }
    let mut chunks = Vec::new();
    let e_shoff = rd64(&data, 0x28)? as usize;
    let e_shentsize = rd16(&data, 0x3A)? as usize;
    let e_shnum = rd16(&data, 0x3C)? as usize;
    let e_shstrndx = rd16(&data, 0x3E)? as usize;
    if e_shoff != 0 && e_shnum > 0 && e_shentsize >= 64 {
        let str_sh = e_shoff + e_shstrndx * e_shentsize;
        let str_off = rd64(&data, str_sh + 0x18)? as usize;
        for i in 0..e_shnum {
            let sh = e_shoff + i * e_shentsize;
            let sh_type = rd32(&data, sh + 4)?;
            let sh_flags = rd64(&data, sh + 8)?;
            let sh_offset = rd64(&data, sh + 0x18)? as usize;
            let sh_size = rd64(&data, sh + 0x20)? as usize;
            let sh_name = rd32(&data, sh)? as usize;
            if sh_type == 1 && (sh_flags & 0x4) != 0 && sh_size >= 4 {
                let name = read_cstr(&data, str_off + sh_name);
                let words = words_of(&data, sh_offset, sh_size)?;
                chunks.push(TextChunk { section: name, words });
            }
        }
    }
    if chunks.is_empty() {
        let e_phoff = rd64(&data, 0x20)? as usize;
        let e_phentsize = rd16(&data, 0x36)? as usize;
        let e_phnum = rd16(&data, 0x38)? as usize;
        for i in 0..e_phnum {
            let ph = e_phoff + i * e_phentsize;
            let p_type = rd32(&data, ph)?;
            let p_flags = rd32(&data, ph + 4)?;
            let p_offset = rd64(&data, ph + 8)? as usize;
            let p_filesz = rd64(&data, ph + 0x20)? as usize;
            let p_vaddr = rd64(&data, ph + 0x10)?;
            if p_type == 1 && (p_flags & 0x1) != 0 && p_filesz >= 4 {
                let words = words_of(&data, p_offset, p_filesz)?;
                chunks.push(TextChunk {
                    section: format!("PT_LOAD@{p_vaddr:#x}"),
                    words,
                });
            }
        }
    }
    if chunks.is_empty() {
        return Err(format!("{path}: no executable sections"));
    }
    Ok(chunks)
}

/// Census-only sub-classifier for the FP/SIMD space
/// (`best_effort_classify` lumps all of it as "FP / SIMD").
fn simd_family(word: u32) -> &'static str {
    if (word & 0x7F80_0000) == 0x1E00_0000 {
        return "fp-scalar";
    }
    let cls = (word >> 24) & 0x1F;
    if cls == 0x0F {
        if (word >> 19) & 0xF == 0 {
            return "simd-mod-imm";
        }
        return "simd-shift-imm";
    }
    if cls == 0x0E {
        let opc5 = (word >> 11) & 0x1F;
        let b21 = (word >> 21) & 1;
        let u = (word >> 29) & 1;
        if b21 == 1 && opc5 == 0x03 {
            return "simd-3reg-logic";
        }
        if b21 == 1 && opc5 == 0x17 {
            return "simd-3reg-addp";
        }
        if b21 == 1 && (opc5 == 0x14 || opc5 == 0x15) {
            return "simd-3reg-pairwise-minmax";
        }
        if b21 == 1 && (opc5 == 0x11 || opc5 == 0x07 || opc5 == 0x13) {
            return "simd-3reg-compare";
        }
        if b21 == 0 && (opc5 == 0x03 || opc5 == 0x0B || opc5 == 0x07 || opc5 == 0x0F) {
            return "simd-3reg-uzp-zip";
        }
        if b21 == 1 && opc5 == 0x0B && u == 0 {
            return "simd-3reg-cnt";
        }
        if b21 == 0 && opc5 == 0x00 {
            return "simd-3reg-dup-ext";
        }
        return "simd-3reg-other";
    }
    if (word & 0xBFFF_0000) == 0x0C40_0000 {
        return "simd-ldst-multi";
    }
    if (word >> 24) & 0x3F == 0x3D {
        return "simd-ldst-single";
    }
    if (word >> 24) & 0x3F == 0x3C {
        return "simd-ldst-unscaled";
    }
    if (word & 0xFF00_0000) == 0xAC00_0000
        || (word & 0xFF00_0000) == 0xAD00_0000
        || (word & 0xFF00_0000) == 0x6C00_0000
        || (word & 0xFF00_0000) == 0x6D00_0000
    {
        return "simd-ldst-pair";
    }
    if cls == 0x1E || cls == 0x1F {
        return "simd-scalar";
    }
    "simd-other"
}

fn family(word: u32) -> String {
    let top4 = (word >> 25) & 0xF;
    let is_simd_space = top4 == 0b0111
        || top4 == 0b1111
        || top4 == 0b0110
        || top4 == 0b1110
        || (word & 0x7F80_0000) == 0x1E00_0000
        || (word >> 24) & 0x1F == 0x1E
        || (word & 0xFF00_0000) == 0xAC00_0000
        || (word & 0xFF00_0000) == 0xAD00_0000
        || (word & 0xFF00_0000) == 0x6C00_0000
        || (word & 0xFF00_0000) == 0x6D00_0000
        || (word & 0xBFFF_0000) == 0x0C40_0000;
    if is_simd_space {
        return simd_family(word).to_string();
    }
    let (kind, name) = best_effort_classify(word);
    format!("{kind:?}:{name}")
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    let mut out_path: Option<String> = None;
    let mut files: Vec<String> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--out" && i + 1 < args.len() {
            out_path = Some(args[i + 1].clone());
            i += 2;
        } else {
            files.push(args[i].clone());
            i += 1;
        }
    }
    if files.is_empty() {
        eprintln!("usage: opcode-census [--out FILE] <elf> [<elf> ...]");
        return ExitCode::from(2);
    }
    let mut o = Orchestrator::new();
    o.machine_mut().cpu[0].sysregs.sctlr_el1 = 0; // MMU off: identity map.
    let mut hist: BTreeMap<String, (u64, u32, String)> = BTreeMap::new();
    let mut total = 0u64;
    let mut implemented = 0u64;
    let mut unimpl = 0u64;
    let mut traps = 0u64;
    let mut other_halt = 0u64;
    let mut wfi = 0u64;
    let mut per_file: Vec<(String, u64, u64)> = Vec::new();
    for path in &files {
        let chunks = match elf_text_chunks(path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("census: skip: {e}");
                continue;
            }
        };
        let mut f_total = 0u64;
        let mut f_unimpl = 0u64;
        for chunk in &chunks {
            for (idx, &word) in chunk.words.iter().enumerate() {
                total += 1;
                f_total += 1;
                if is_guest_trap_word(word) {
                    traps += 1;
                    continue;
                }
                {
                    let m = o.machine_mut();
                    let s = (CODE - RAM_BASE) as usize;
                    m.ram[s..s + 4].copy_from_slice(&word.to_le_bytes());
                    let cpu = &mut m.cpu[0];
                    cpu.pc = CODE;
                    cpu.pstate = 0;
                    cpu.sp = USP;
                    cpu.regs = [SCRATCH; 31];
                    cpu.qregs = [[0x0102_0304_0506_0708, 0x1112_1314_1516_1718]; 32];
                }
                o.clear_halt();
                match o.step_vcpu() {
                    StepOutcome::Continue => implemented += 1,
                    StepOutcome::Halted(HaltReason::IllegalInstruction { .. }) => {
                        unimpl += 1;
                        f_unimpl += 1;
                        let fam = family(word);
                        let loc = format!("{}:{}+{:#x}", path, chunk.section, idx * 4);
                        hist.entry(fam)
                            .and_modify(|e| e.0 += 1)
                            .or_insert((1, word, loc));
                    }
                    StepOutcome::Halted(_) => {
                        other_halt += 1;
                    }
                    StepOutcome::WfiYield { .. } => {
                        wfi += 1;
                    }
                }
            }
        }
        per_file.push((path.clone(), f_total, f_unimpl));
    }
    let mut rows: Vec<(&String, &(u64, u32, String))> = hist.iter().collect();
    rows.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then(a.0.cmp(b.0)));
    let mut text = String::new();
    text.push_str("# Opcode census (T782 Step 1c): unimplemented families, ranked\n");
    text.push_str(&format!(
        "# words={total} implemented={implemented} unimplemented={unimpl} \
         guest-traps={traps} other-halt={other_halt} wfi={wfi}\n"
    ));
    for (path, ft, fu) in &per_file {
        text.push_str(&format!("# file {path}: words={ft} unimplemented={fu}\n"));
    }
    text.push_str("# rank count family example-word example-loc\n");
    for (rank, (fam, (count, word, loc))) in rows.iter().enumerate() {
        text.push_str(&format!(
            "{:>4} {:>8}  {:<28} {:#010x}  {}\n",
            rank + 1,
            count,
            fam,
            word,
            loc
        ));
    }
    print!("{text}");
    if let Some(out) = out_path {
        if let Err(e) = fs::write(&out, &text) {
            eprintln!("census: cannot write {out}: {e}");
            return ExitCode::from(1);
        }
    }
    ExitCode::SUCCESS
}
