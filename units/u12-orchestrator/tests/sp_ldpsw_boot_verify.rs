//! Full-boot verification for the SP-relative LDPSW fix (2026-10-04).
//!
//! After the memblock SUB fix (6da41b8), the kernel halted at step 20,610,084
//! on `ldpsw x9, x10, [sp]` (0x69402BE9) -- LDPSW was excluded from the
//! u12 fast-path pair arm and U2 traps all SP-relative pairs. This test
//! boots past that point and RAM-searches for panic strings.
//!
//! Per the Panic Verification Rule: any fix claim MUST include a RAM search
//! for both "Failed to allocate" and "Kernel panic - not syncing".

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

// Step at which the kernel halted on the LDPSW trap before the fix.
const LDPSW_HALT_STEP: u64 = 20_610_084;

fn find_in_ram(ram: &[u8], needle: &[u8]) -> Option<usize> {
    ram.windows(needle.len()).position(|w| w == needle)
}

#[test]
fn test_full_boot_past_ldpsw_halt_no_panic() {
    let kernel_path = find_file(KERNEL_CANDIDATES).expect("kernel Image not found");
    let dtb_path = Some(manifest_dtb())
        .filter(|p| p.exists())
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| find_file(DTB_CANDIDATES))
        .expect("DTB not found");
    let kernel_bytes = fs::read(&kernel_path).expect("kernel Image not found");
    let dtb_bytes = fs::read(&dtb_path).expect("DTB not found");
    let mut orch = Orchestrator::new();
    {
        let k_off = (KERNEL_LOAD_PA - RAM_BASE) as usize;
        orch.machine_mut().ram[k_off..k_off + kernel_bytes.len()].copy_from_slice(&kernel_bytes);
        let d_off = (DTB_PA - RAM_BASE) as usize;
        orch.machine_mut().ram[d_off..d_off + dtb_bytes.len()].copy_from_slice(&dtb_bytes);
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

    let max_steps = 30_000_000u64;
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
    println!("booted {} steps, halt: {:?}", steps, halted_at);

    // Must have proceeded past the old LDPSW halt point.
    assert!(
        steps > LDPSW_HALT_STEP,
        "boot did not pass the LDPSW halt point ({} steps)",
        steps
    );

    // MANDATORY RAM search for panic strings.
    // NOTE: search for FORMATTED messages (with values), not the printk
    // format strings (which always live in .rodata, e.g.
    // "Failed to allocate %llu bytes ..." and
    // "Kernel panic - not syncing: %s"). A real panic prints the values:
    // "Failed to allocate 0x1000 bytes below 0x0".
    let ram = &orch.machine().ram;
    let fail_alloc = find_in_ram(ram, b"Failed to allocate 0x");
    let kernel_panic = find_in_ram(ram, b"Kernel panic - not syncing: Failed");

    if let Some(off) = fail_alloc {
        let end = (off + 120).min(ram.len());
        println!(
            "FOUND 'Failed to allocate' at RAM offset {:#x}: {:?}",
            off,
            String::from_utf8_lossy(&ram[off..end])
        );
    }
    if let Some(off) = kernel_panic {
        let end = (off + 120).min(ram.len());
        println!(
            "FOUND 'Kernel panic' at RAM offset {:#x}: {:?}",
            off,
            String::from_utf8_lossy(&ram[off..end])
        );
    }

    assert!(fail_alloc.is_none(), "'Failed to allocate 0x' found in RAM");
    assert!(
        kernel_panic.is_none(),
        "'Kernel panic - not syncing: Failed' found in RAM"
    );
    println!(
        "RAM SEARCH CLEAN: no panic strings after {} steps (past LDPSW halt)",
        steps
    );
}
