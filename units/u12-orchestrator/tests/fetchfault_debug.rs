//! Debug: FetchFault at VA 0xffffff8009456158, step 20,738,874.
//! Dumps MMU sysregs and manually walks the page table for the faulting VA.

use std::fs;
use u12_orchestrator::{Orchestrator, StepOutcome};

// Kernel Image + DTB are host files, not repo files: resolve them from a
// candidate list so the same test runs on the sandbox and on the box.
// Precedent: vmemmap_l2_verify.rs in this directory. The in-tree DTB is
// anchored at CARGO_MANIFEST_DIR so it resolves in any worktree regardless
// of the process working directory (a bare relative path would not: cargo
// runs integration tests with cwd = the package dir).
const KERNEL_CANDIDATES: &[&str] = &[
    "/mnt/sdb1/aosp/Image",
    "/mnt/sdc3/muse/kernel-primary/guest-inputs/Image",
    "/home/hatch/workspace/.cache-aosp/Image",
];

const DTB_CANDIDATES: &[&str] = &[
    "/mnt/sdb1/wt-boot150m/guest-image/minimal-virt.dtb",
    "/home/hatch/workspace/androidwebgpu/guest-image/minimal-virt.dtb",
];

fn manifest_dtb() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../guest-image/minimal-virt.dtb")
}

fn find_file(candidates: &[&str]) -> Option<String> {
    for c in candidates {
        if std::path::Path::new(c).exists() {
            return Some(c.to_string());
        }
    }
    None
}

const KERNEL_LOAD_PA: u64 = 0x4008_0000;
const DTB_PA: u64 = 0x4820_0000;
const RAM_BASE: u64 = 0x4000_0000;
const FLAG_Z: u64 = 0x4000_0000;

// T782 Lane H: the DTB promises an initrd at 0x48000000-0x48001a00 and
// rdinit=/init. With nothing loaded there the kernel halts by design at
// ~22.37M steps (machine_halt) before any fault point, so the test
// cannot observe what it claims (adjudication
// findings-t782-translationfault-adjudication.md, Verdict:
// TEST-HARNESS ISSUE). Load the T773 golden static initramfs
// (guest-inputs/initramfs.cpio, SHA-256 49b60742..., 6,656 B -- exactly
// the DTB-claimed window) at the claimed range so the boot proceeds past
// machine_halt.
const INITRAMFS_CANDIDATES: &[&str] = &[
    "/mnt/sdc3/muse/kernel-primary/guest-inputs/initramfs.cpio",
    "/mnt/sdb1/guest-inputs/initramfs.cpio",
];
const INITRD_LOAD_PA: u64 = 0x4800_0000;
const INITRD_END_PA: u64 = 0x4800_1a00; // DTB /chosen linux,initrd-end

// machine_halt tail: the kernel deliberate self-branch at the end of
// machine_halt (0xffffff80081842c0). The emulator parks it as a WFI
// yield. A halt here means no init ran: a harness failure, not a boot
// failure.
const MACHINE_HALT_PC: u64 = 0xffffff80_0818_42c0;

// Marker the T773 static /init prints on the UART when it starts.
const PID1_MARKER: &[u8] = b"[PATHN-TRACK-B] ARM64 STATIC /INIT LAUNCHED (PID 1)";

// D21: floor for the boot-to-init step count, re-measured under the
// patched in-tree DTB from a boot that reaches init (marker step
// 148,000,000; floor = measured step minus 8M margin for probe
// granularity + boot-path jitter).
const INIT_MARKER_STEP_FLOOR: u64 = 140_000_000;


const FAULT_VA: u64 = 0xffffff80_0945_6158;

fn read_u64(ram: &[u8], pa: u64) -> Option<u64> {
    let off = pa.checked_sub(RAM_BASE)? as usize;
    if off + 8 > ram.len() {
        return None;
    }
    Some(u64::from_le_bytes(ram[off..off + 8].try_into().unwrap()))
}

#[test]
fn debug_fetchfault_walk() {
    let kernel_path = find_file(KERNEL_CANDIDATES).expect("kernel Image not found");
    let dtb_path = Some(manifest_dtb())
        .filter(|p| p.exists())
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| find_file(DTB_CANDIDATES))
        .expect("DTB not found");
    let kernel_bytes = fs::read(&kernel_path).expect("kernel Image not found");
    let dtb_bytes = fs::read(&dtb_path).expect("DTB not found");
    let initramfs_path =
        find_file(INITRAMFS_CANDIDATES).expect("initramfs not found (T773 golden static initramfs.cpio)");
    let initramfs_bytes = fs::read(&initramfs_path).expect("initramfs not found");
    assert!(
        INITRD_LOAD_PA + initramfs_bytes.len() as u64 <= INITRD_END_PA,
        "initramfs ({} bytes) overflows the DTB-claimed initrd window 0x48000000-0x48001a00",
        initramfs_bytes.len()
    );
    let mut orch = Orchestrator::new();
    orch.set_guest_quirks_enabled(true);
    {
        let k_off = (KERNEL_LOAD_PA - RAM_BASE) as usize;
        orch.machine_mut().ram[k_off..k_off + kernel_bytes.len()].copy_from_slice(&kernel_bytes);
        let d_off = (DTB_PA - RAM_BASE) as usize;
        orch.machine_mut().ram[d_off..d_off + dtb_bytes.len()].copy_from_slice(&dtb_bytes);
        let i_off = (INITRD_LOAD_PA - RAM_BASE) as usize;
        orch.machine_mut().ram[i_off..i_off + initramfs_bytes.len()]
            .copy_from_slice(&initramfs_bytes);
    }
    {
        let cpu = &mut orch.machine_mut().cpu[0];
        cpu.pc = KERNEL_LOAD_PA;
        cpu.sp = 0;
        cpu.regs = [0; 31];
        cpu.regs[0] = DTB_PA;
        cpu.regs[4] = KERNEL_LOAD_PA;
        cpu.pstate = FLAG_Z;
    }

    let max_steps = 160_000_000u64;
    let mut halted_at = None;
    for _ in 0..max_steps {
        match orch.step_vcpu() {
            StepOutcome::Continue => {}
            other => {
                halted_at = Some(other);
                break;
            }
        }
    }
    let steps = orch.steps();
    let pc = orch.machine().cpu[0].pc;
    let uart = &orch.console().tx_bytes;
    println!("booted {} steps, halt: {:?}, pc={:#x}", steps, halted_at, pc);
    println!("UART: {} bytes", uart.len());
    println!(
        "UART tail: {}",
        String::from_utf8_lossy(&uart[uart.len().saturating_sub(2000)..])
    );

    let m = orch.machine();
    let sr = &m.cpu[0].sysregs;
    println!("sctlr_el1 = {:#018x}", sr.sctlr_el1);
    println!("tcr_el1   = {:#018x}", sr.tcr_el1);
    println!("ttbr0_el1 = {:#018x}", sr.ttbr0_el1);
    println!("ttbr1_el1 = {:#018x}", sr.ttbr1_el1);
    println!("pc        = {:#018x}", m.cpu[0].pc);

    // Manual page-table walk for FAULT_VA (4K granule assumed; verify from TCR).
    let tcr = sr.tcr_el1;
    let tg1 = (tcr >> 30) & 0x3;
    let t1sz = (tcr >> 16) & 0x3f;
    println!("TG1={:#b} T1SZ={}", tg1, t1sz);
    // 4K granule: TG1=0b10
    let ia_bits = 64 - t1sz as u32;
    println!("IA bits = {}", ia_bits);

    // Determine start level for 4K granule.
    let start_level: u32 = if ia_bits > 39 {
        0
    } else if ia_bits > 30 {
        1
    } else if ia_bits > 21 {
        2
    } else {
        3
    };
    println!("start_level = {}", start_level);

    let mut table_base = sr.ttbr1_el1 & 0x0000_FFFF_FFFF_F000;
    println!("ttbr1 base (masked) = {:#x}", table_base);
    let ranges: [(u32, u32, u32); 4] = [(0, 47, 39), (1, 38, 30), (2, 29, 21), (3, 20, 12)];
    for (level, hi, lo) in ranges {
        if level < start_level {
            continue;
        }
        let width = hi - lo + 1;
        let index = (FAULT_VA >> lo) & ((1u64 << width) - 1);
        let entry_pa = table_base + index * 8;
        let desc = read_u64(&m.ram, entry_pa);
        println!(
            "L{}: index={:#x} (bits [{}:{}]) entry_pa={:#x} desc={}",
            level,
            index,
            hi,
            lo,
            entry_pa,
            match desc {
                Some(d) => format!("{:#018x} {}", d, describe_desc(d, level)),
                None => "<unreadable>".to_string(),
            }
        );
        let d = match desc {
            Some(d) => d,
            None => break,
        };
        match d & 0b11 {
            0b11 => {
                // Table descriptor -> next level
                table_base = d & 0x0000_FFFF_FFFF_F000;
                if level == 3 {
                    println!("  -> page descriptor: output base {:#x}", d & 0x0000_FFFF_FFFF_F000);
                    let out_pa = (d & 0x0000_FFFF_FFFF_F000) | (FAULT_VA & 0xfff);
                    println!("  -> final PA = {:#x}", out_pa);
                    break;
                }
            }
            0b01 => {
                // Block descriptor
                let out_mask: u64 = match level {
                    0 => 0x0000_FFFF_C000_0000, // 1GB block: bits [47:30]
                    1 => 0x0000_FFFF_C000_0000,
                    2 => 0x0000_FFFF_FFE0_0000, // 2MB block: bits [47:21]
                    _ => 0,
                };
                let out_pa = (d & out_mask) | (FAULT_VA & !out_mask & 0x0000_FFFF_FFFF_FFFF);
                println!("  -> block descriptor: output PA = {:#x}", out_pa);
                break;
            }
            _ => {
                println!("  -> INVALID/RESERVED descriptor: walk fails here");
                break;
            }
        }
    }

    // What do neighboring kernel-text VAs translate to? Sanity: VA just below.
    println!("--- done ---");

    // Lane H harness guards (same as the boot-verify tests): a halt at the
    // machine_halt tail means no init ran, and the PID1 marker is the
    // positive control that init actually ran.
    assert!(
        pc != MACHINE_HALT_PC,
        "kernel halted: no init (halt pc {:#x} is the machine_halt tail; the initramfs did not run)",
        pc
    );
    let pid1 = uart
        .windows(PID1_MARKER.len())
        .any(|w| w == PID1_MARKER);
    println!("PID1 marker in UART: {}", pid1);
    assert!(
        pid1,
        "init did not run: PID1 marker not in UART ({} bytes captured)",
        uart.len()
    );

    // D21 re-measured threshold: the PID1 marker lands at step
    // 148,000,000 under the patched in-tree DTB (scratch probe
    // b21-marker-probe-patched-dtb3.log, 1M-step granularity, so the
    // true marker step is in (147M, 148M]). The floor is the measured
    // step minus an 8M margin. A boot that stalls at ~46M (no timer)
    // or halts at 22.37M (machine_halt, no init) cannot pass this;
    // the old sub-22.37M halt-step constants pass vacuously on such
    // boots and are kept only as the historical fault-point record.
    assert!(
        steps > INIT_MARKER_STEP_FLOOR,
        "boot did not run to the init marker region ({} steps; marker measured at 148M)",
        steps
    );
}

fn describe_desc(d: u64, level: u32) -> String {
    match d & 0b11 {
        0b00 => "(invalid)".to_string(),
        0b01 => {
            if level == 3 {
                "(reserved-at-L3)".to_string()
            } else {
                "(block)".to_string()
            }
        }
        0b10 => "(reserved)".to_string(),
        _ => {
            if level == 3 {
                "(page)".to_string()
            } else {
                "(table)".to_string()
            }
        }
    }
}
